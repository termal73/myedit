//! Background jobs: analysis (layout + schema), filtering (with the query
//! plan: projection, ORDER BY, LIMIT, aggregates) and export. They work the
//! same for every record format through [`Reader`].

use std::borrow::Cow;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::eval::Filter;
use crate::plan::{key_at, project, AggTable, Groups, Key, Plan, SortKey, MAX_SORT};
use crate::pretty::minify;
use crate::records::{layout_columns, Format, Reader};
use crate::scan::{Control, Layout, RecordKind};
use crate::schema::Schema;
use crate::value::{write_json, JVal, Need};
use crate::Source;

/// Matches a [`FilterJob`] delivers at most (and the UI keeps); counting
/// continues past it.
pub const MAX_STORED_MATCHES: usize = 5_000_000;

/// Minimum time between partial schema publications.
const PUBLISH_EVERY: Duration = Duration::from_millis(150);

/// A record that matched a filter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    /// Byte range of the record (whitespace trimmed).
    pub range: Range<u64>,
    /// 0-based line where the record starts.
    pub line: u64,
    /// 0-based ordinal of the record in the file (`None` when the literal
    /// fast path skipped records without counting them).
    pub index: Option<u64>,
    /// Format tag of the record (SQL: column set and syntax).
    pub meta: u32,
}

/// What an analysis is doing.
#[derive(Clone, Debug, PartialEq)]
pub enum Stage {
    /// Locating the records (structural passes).
    Layout,
    /// Describing the records.
    Schema,
    Done,
    Cancelled,
}

struct AnalysisShared {
    ctl: Control,
    stage: Mutex<Stage>,
    layout: Mutex<Option<Arc<Layout>>>,
    schema: Mutex<Option<Arc<Schema>>>,
    generation: AtomicU64,
    finished: AtomicBool,
    elapsed: Mutex<Option<Duration>>,
}

/// Locates the records and infers the schema in the background, publishing
/// partial schemas (from the start of the file onwards) while it runs.
pub struct AnalysisJob {
    shared: Arc<AnalysisShared>,
}

impl Layout {
    /// Lays out a file of any [`Format`]. `None` if cancelled.
    pub fn build_format<S: Source + ?Sized>(
        src: &S,
        format: Format,
        ctl: &Control,
    ) -> Option<Layout> {
        match format {
            Format::Json(m) => Layout::build(src, m, ctl),
            Format::Csv(d) => Layout::build_csv(src, d, ctl),
            Format::Sql(d) => Layout::build_sql(src, d, ctl),
        }
    }
}

/// Adds one record to a schema, whatever its format.
fn describe(reader: &Reader<'_>, s: &mut Schema, bytes: &[u8], start: u64, meta: u32) {
    match reader.fields(bytes, meta) {
        None => s.add_record(bytes, start),
        Some(Ok(f)) => s.add_fields(&f),
        Some(Err(e)) => s.add_error(start, e.to_string()),
    }
}

impl AnalysisJob {
    /// `sample`: describe only the records in roughly the first `sample`
    /// bytes (the schema is then marked incomplete).
    pub fn spawn<S: Source + 'static>(
        src: Arc<S>,
        format: impl Into<Format>,
        sample: Option<u64>,
        on_update: impl Fn() + Send + 'static,
    ) -> AnalysisJob {
        AnalysisJob::start(src, Err(format.into()), sample, on_update)
    }

    /// Describes the records of an existing layout (e.g. another table of
    /// the same SQL dump) without locating them again.
    pub fn spawn_layout<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        on_update: impl Fn() + Send + 'static,
    ) -> AnalysisJob {
        AnalysisJob::start(src, Ok(layout), None, on_update)
    }

    fn start<S: Source + 'static>(
        src: Arc<S>,
        what: Result<Arc<Layout>, Format>,
        sample: Option<u64>,
        on_update: impl Fn() + Send + 'static,
    ) -> AnalysisJob {
        let shared = Arc::new(AnalysisShared {
            ctl: Control::default(),
            stage: Mutex::new(Stage::Layout),
            layout: Mutex::new(None),
            schema: Mutex::new(None),
            generation: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            elapsed: Mutex::new(None),
        });
        let sh = shared.clone();
        thread::spawn(move || {
            let t0 = Instant::now();
            let ok = run_analysis(&*src, what, sample, &sh, &on_update);
            *sh.stage.lock().unwrap() = if ok { Stage::Done } else { Stage::Cancelled };
            *sh.elapsed.lock().unwrap() = Some(t0.elapsed());
            sh.finished.store(true, Ordering::Release);
            on_update();
        });
        AnalysisJob { shared }
    }

    pub fn stage(&self) -> Stage {
        self.shared.stage.lock().unwrap().clone()
    }

    /// Progress of the current stage (0..=1).
    pub fn progress(&self) -> f32 {
        self.shared.ctl.progress()
    }

    /// The record layout, once located (CSV: refreshed with the column
    /// types of the full analysis when it ends).
    pub fn layout(&self) -> Option<Arc<Layout>> {
        self.shared.layout.lock().unwrap().clone()
    }

    /// The latest published schema.
    pub fn schema(&self) -> Option<Arc<Schema>> {
        self.shared.schema.lock().unwrap().clone()
    }

    /// Increases every time a new schema is published.
    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    /// Total running time, once finished.
    pub fn elapsed(&self) -> Option<Duration> {
        *self.shared.elapsed.lock().unwrap()
    }

    pub fn cancel(&self) {
        self.shared.ctl.cancel.store(true, Ordering::Relaxed);
    }

    /// Runs the whole analysis on the calling thread.
    pub fn run_blocking<S: Source + ?Sized>(
        src: &S,
        format: impl Into<Format>,
    ) -> Option<(Layout, Schema)> {
        let ctl = Control::default();
        let layout = Layout::build_format(src, format.into(), &ctl)?;
        let schema = describe_all(src, &layout, &ctl)?;
        Some((
            with_inferred_types(&layout, &schema).unwrap_or(layout),
            schema,
        ))
    }
}

impl Drop for AnalysisJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn describe_all<S: Source + ?Sized>(src: &S, layout: &Layout, ctl: &Control) -> Option<Schema> {
    let reader = Reader::all(layout);
    let mut schema = Schema::default();
    let ok = layout.drive(
        src,
        ctl,
        None,
        Schema::default,
        |s, r| describe(&reader, s, r.bytes, r.start, r.meta),
        |s, _| schema.merge(&s),
    );
    schema.complete = ok;
    ok.then_some(schema)
}

/// A CSV layout reading columns with the types the full analysis found.
fn with_inferred_types(layout: &Layout, schema: &Schema) -> Option<Layout> {
    let RecordKind::Csv(c) = &layout.kind else {
        return None;
    };
    let mut c2 = (**c).clone();
    for (i, name) in c.columns.iter().enumerate() {
        if let Some(n) = schema.node(&crate::query::Path(vec![crate::query::Seg::Key(
            name.clone(),
        )])) {
            c2.col_types[i] = n.stats.col_type();
        }
    }
    if c2 == **c {
        return None;
    }
    let mut l = layout.clone();
    l.kind = RecordKind::Csv(Arc::new(c2));
    Some(l)
}

fn run_analysis<S: Source + ?Sized>(
    src: &S,
    what: Result<Arc<Layout>, Format>,
    sample: Option<u64>,
    sh: &AnalysisShared,
    on_update: &dyn Fn(),
) -> bool {
    let layout = match what {
        Ok(l) => l,
        Err(format) => match Layout::build_format(src, format, &sh.ctl) {
            Some(l) => Arc::new(l),
            None => return false,
        },
    };
    *sh.layout.lock().unwrap() = Some(layout.clone());
    *sh.stage.lock().unwrap() = Stage::Schema;
    on_update();
    let reader = Reader::all(&layout);
    let mut global = Schema::default();
    let mut last = Instant::now() - PUBLISH_EVERY;
    let publish = |s: &Schema| {
        *sh.schema.lock().unwrap() = Some(Arc::new(s.clone()));
        sh.generation.fetch_add(1, Ordering::Release);
        on_update();
    };
    let limit = sample.map(|b| layout_start(&layout) + b);
    let stop = AtomicBool::new(false);
    let ok = layout.drive(
        src,
        &sh.ctl,
        None,
        Schema::default,
        |s, r| {
            if limit.is_some_and(|l| r.start >= l) {
                stop.store(true, Ordering::Relaxed);
                return;
            }
            describe(&reader, s, r.bytes, r.start, r.meta)
        },
        |s, _| {
            global.merge(&s);
            if limit.is_some() && stop.load(Ordering::Relaxed) {
                sh.ctl.cancel.store(true, Ordering::Relaxed);
            }
            if last.elapsed() >= PUBLISH_EVERY {
                last = Instant::now();
                publish(&global);
            }
        },
    );
    let sampled = limit.is_some() && stop.load(Ordering::Relaxed);
    global.complete = ok && !sampled;
    if global.complete {
        if let Some(l) = with_inferred_types(&layout, &global) {
            *sh.layout.lock().unwrap() = Some(Arc::new(l));
        }
    }
    publish(&global);
    ok || sampled
}

fn layout_start(l: &Layout) -> u64 {
    match &l.kind {
        RecordKind::Array(c) => c.open,
        _ => 0,
    }
}

/// A matching record inside a chunk.
struct Hit {
    range: Range<u64>,
    rel: u64,
    idx: u64,
    meta: u32,
    bytes: Option<Vec<u8>>,
    key: Option<Vec<Key>>,
}

struct Acc {
    hits: Vec<Hit>,
    groups: Option<Groups>,
    /// Matches folded into groups.
    folded: u64,
    records: u64,
    errors: u64,
    deep: u64,
}

/// Totals of a run: (records, matched, invalid). `records` is `u64::MAX`
/// when the literal fast path skipped records without counting.
type Totals = (u64, u64, u64);

/// Shared counters a job exposes while running.
struct Counters<'c> {
    matched: &'c AtomicU64,
    errors: &'c AtomicU64,
    deep: &'c AtomicU64,
}

/// Runs a plan over every record in parallel; `sink` receives each chunk's
/// matches (with absolute lines / ordinals) and groups in file order.
/// `None` if cancelled.
fn drive_plan<S: Source + ?Sized>(
    src: &S,
    layout: &Layout,
    plan: &Plan,
    ctl: &Control,
    counters: Option<Counters<'_>>,
    keep_bytes: bool,
    mut sink: impl FnMut(Vec<(Match, Option<Vec<u8>>, Option<Vec<Key>>)>, Option<Groups>),
) -> Option<Totals> {
    // Column index paths (`.[2]`) of CSV / SQL become column names.
    let bound = plan
        .filter
        .as_ref()
        .and_then(|f| layout_columns(layout).and_then(|c| f.bind_columns(c)));
    let filter: Option<&Filter> = bound.as_ref().or(plan.filter.as_deref());
    let need = plan.need(filter);
    let reader = Reader::new(layout, &need);
    let tabular = reader.is_tabular();
    // In JSON Lines a mandatory literal lets whole chunks be skipped
    // without splitting lines; the record count is then unknown.
    let hint = match (&layout.kind, filter) {
        (RecordKind::Lines, Some(f)) => f.mandatory_literal(),
        _ => None,
    };
    let cap = plan.limit.map(|l| {
        usize::try_from(l.saturating_add(plan.offset))
            .unwrap_or(usize::MAX)
            .min(MAX_SORT)
    });
    let ordered = !plan.order.is_empty();
    let desc = Arc::new(plan.order.iter().map(|o| o.desc).collect::<Vec<bool>>());
    let mut records = 0u64;
    let mut matched = 0u64;
    let mut errors = 0u64;
    let mut deep = 0u64;
    let ok = layout.drive(
        src,
        ctl,
        hint,
        || Acc {
            hits: Vec::new(),
            groups: None,
            folded: 0,
            records: 0,
            errors: 0,
            deep: 0,
        },
        |a, r| {
            a.records += 1;
            if let Some(f) = filter {
                if !reader.prefilter(f, r.bytes) {
                    return;
                }
            }
            let v = match reader.value(r.bytes, r.meta, &need) {
                Ok(v) => v,
                Err(e) if e.is_too_deep() => {
                    a.deep += 1;
                    return;
                }
                Err(_) => {
                    a.errors += 1;
                    return;
                }
            };
            if filter.is_some_and(|f| !f.eval_value(&v, tabular)) {
                return;
            }
            if let Some(agg) = &plan.aggregate {
                a.groups
                    .get_or_insert_with(Groups::default)
                    .add(agg, &v, tabular);
                a.folded += 1;
                return;
            }
            let key = ordered.then(|| {
                plan.order
                    .iter()
                    .map(|o| key_at(&v, &o.path, o.func, tabular))
                    .collect::<Vec<Key>>()
            });
            a.hits.push(Hit {
                range: r.start..r.start + r.bytes.len() as u64,
                rel: r.rel_line,
                idx: a.records - 1,
                meta: r.meta,
                bytes: keep_bytes.then(|| r.bytes.to_vec()),
                key,
            });
            // Ordered with LIMIT: keep only the chunk's best candidates.
            if let (true, Some(cap)) = (ordered, cap) {
                if a.hits.len() >= 2 * cap.max(1024) {
                    let d = desc.clone();
                    a.hits.sort_by(|x, y| {
                        SortKey {
                            keys: x.key.clone().unwrap_or_default(),
                            desc: d.clone(),
                            seq: x.idx,
                        }
                        .cmp(&SortKey {
                            keys: y.key.clone().unwrap_or_default(),
                            desc: d.clone(),
                            seq: y.idx,
                        })
                    });
                    a.hits.truncate(cap);
                    a.hits.sort_by_key(|h| h.idx);
                }
            }
        },
        |a, line| {
            let base = records;
            records += a.records;
            errors += a.errors;
            deep += a.deep;
            matched += a.hits.len() as u64 + a.folded;
            if let Some(c) = &counters {
                c.matched.store(matched, Ordering::Relaxed);
                c.errors.store(errors, Ordering::Relaxed);
                c.deep.store(deep, Ordering::Relaxed);
            }
            let hits = a
                .hits
                .into_iter()
                .map(|h| {
                    (
                        Match {
                            range: h.range,
                            line: line + h.rel,
                            index: hint.is_none().then_some(base + h.idx),
                            meta: h.meta,
                        },
                        h.bytes,
                        h.key,
                    )
                })
                .collect();
            sink(hits, a.groups);
        },
    );
    ok.then_some((
        if hint.is_some() { u64::MAX } else { records },
        matched,
        errors,
    ))
}

struct FilterShared {
    ctl: Control,
    records: AtomicU64,
    matched: AtomicU64,
    errors: AtomicU64,
    too_deep: AtomicU64,
    finished: AtomicBool,
    /// LIMIT reached: the run stopped early on purpose.
    limited: AtomicBool,
    elapsed: Mutex<Option<Duration>>,
    table: Mutex<Option<AggTable>>,
    error: Mutex<Option<String>>,
    /// Matching records (aggregates: rows folded into groups).
    folded: AtomicU64,
}

/// Evaluates a filter (or a whole [`Plan`]) in parallel and delivers the
/// matches: streamed in file order, or at the end in ORDER BY order, or as
/// an aggregate table.
pub struct FilterJob {
    shared: Arc<FilterShared>,
    rx: Receiver<Vec<Match>>,
    ordered: bool,
}

/// Ordered matches kept while running.
enum Sorted {
    /// LIMIT: the best `cap` so far (a max-heap of the kept ones).
    Top(BinaryHeap<(SortKey, MatchOrd)>, usize),
    /// No LIMIT: everything, up to [`MAX_SORT`].
    All(Vec<(SortKey, Match)>),
}

/// `Match` wrapper so it can sit in a heap (ordered by the key only).
#[derive(Debug)]
struct MatchOrd(Match);
impl PartialEq for MatchOrd {
    fn eq(&self, _: &MatchOrd) -> bool {
        true
    }
}
impl Eq for MatchOrd {}
impl PartialOrd for MatchOrd {
    fn partial_cmp(&self, o: &MatchOrd) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for MatchOrd {
    fn cmp(&self, _: &MatchOrd) -> std::cmp::Ordering {
        std::cmp::Ordering::Equal
    }
}

/// The layout a plan runs on: a SQL dump switches to the FROM table (JSON
/// and CSV ignore FROM).
pub fn plan_layout<'l>(layout: &'l Layout, plan: &Plan) -> Result<Cow<'l, Layout>, String> {
    let (Some(t), Some((sql, sel))) = (&plan.table, layout.sql()) else {
        return Ok(Cow::Borrowed(layout));
    };
    match sql.table(t) {
        Some(i) if i == sel => Ok(Cow::Borrowed(layout)),
        Some(i) => Ok(Cow::Owned(layout.with_table(i).expect("table exists"))),
        None => Err(format!(
            "La tabla «{t}» no está en el volcado (tablas: {})",
            sql.tables
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// Runs `plan` to completion on the calling thread: ordered matches (or the
/// aggregate table). Used by the job and by tests.
fn execute<S: Source + ?Sized>(
    src: &S,
    layout: &Layout,
    plan: &Plan,
    sh: &FilterShared,
    limit_store: usize,
    mut deliver: impl FnMut(Vec<Match>),
    on_update: &dyn Fn(),
) {
    let layout = match plan_layout(layout, plan) {
        Ok(l) => l,
        Err(e) => {
            *sh.error.lock().unwrap() = Some(e);
            return;
        }
    };
    let layout: &Layout = &layout;
    let counters = Some(Counters {
        matched: &sh.matched,
        errors: &sh.errors,
        deep: &sh.too_deep,
    });
    let mut last = Instant::now();
    if let Some(agg) = &plan.aggregate {
        let mut all = Groups::default();
        let r = drive_plan(src, layout, plan, &sh.ctl, counters, false, |_, g| {
            if let Some(g) = g {
                all.merge(g);
            }
        });
        if let Some((rec, matched, _)) = r {
            sh.records.store(rec, Ordering::Relaxed);
            sh.folded.store(matched, Ordering::Relaxed);
            let t = AggTable::build(plan, agg, all);
            sh.matched.store(t.rows.len() as u64, Ordering::Relaxed);
            *sh.table.lock().unwrap() = Some(t);
        }
        return;
    }
    if plan.limit == Some(0) {
        // LIMIT 0 (with or without OFFSET): no rows, nothing to scan.
        sh.matched.store(0, Ordering::Relaxed);
        return;
    }
    if plan.order.is_empty() {
        // Streaming in file order; LIMIT stops early.
        let offset = plan.offset;
        let stop_at = plan.limit.map(|l| l.saturating_add(offset));
        let mut seen = 0u64;
        let mut sent = 0usize;
        let ctl = &sh.ctl;
        let r = drive_plan(src, layout, plan, ctl, counters, false, |v, _| {
            if sh.limited.load(Ordering::Relaxed) {
                return;
            }
            let mut batch = Vec::new();
            for (m, _, _) in v {
                seen += 1;
                if seen <= offset {
                    continue;
                }
                if sent < limit_store {
                    batch.push(m);
                    sent += 1;
                }
                if stop_at.is_some_and(|s| seen >= s) {
                    sh.limited.store(true, Ordering::Relaxed);
                    sh.matched.store(seen - offset, Ordering::Relaxed);
                    ctl.cancel.store(true, Ordering::Relaxed);
                    break;
                }
            }
            if !batch.is_empty() {
                deliver(batch);
            }
            if last.elapsed() >= Duration::from_millis(50) {
                last = Instant::now();
                on_update();
            }
        });
        if let Some((rec, _, _)) = r {
            sh.records.store(rec, Ordering::Relaxed);
        }
        if offset > 0 && !sh.limited.load(Ordering::Relaxed) {
            sh.matched
                .store(seen.saturating_sub(offset), Ordering::Relaxed);
        }
        return;
    }
    // ORDER BY.
    let desc = Arc::new(plan.order.iter().map(|o| o.desc).collect::<Vec<bool>>());
    let mut sorted = match plan.limit {
        Some(l) => Sorted::Top(
            BinaryHeap::new(),
            usize::try_from(l.saturating_add(plan.offset)).unwrap_or(usize::MAX),
        ),
        None => Sorted::All(Vec::new()),
    };
    let ctl = &sh.ctl;
    let mut seq = 0u64;
    let r = drive_plan(src, layout, plan, ctl, counters, false, |v, _| {
        for (m, _, key) in v {
            let k = SortKey {
                keys: key.unwrap_or_default(),
                desc: desc.clone(),
                seq,
            };
            seq += 1;
            match &mut sorted {
                Sorted::Top(h, cap) => {
                    if *cap == 0 {
                        continue;
                    }
                    if h.len() < *cap {
                        if h.len() >= MAX_SORT {
                            // A huge LIMIT must not bypass the bound.
                            *sh.error.lock().unwrap() = Some(format!(
                                "ORDER BY admite hasta {} resultados (LIMIT + OFFSET); reduce el LIMIT",
                                MAX_SORT
                            ));
                            ctl.cancel.store(true, Ordering::Relaxed);
                            return;
                        }
                        h.push((k, MatchOrd(m)));
                    } else if h.peek().is_some_and(|(top, _)| k < *top) {
                        h.pop();
                        h.push((k, MatchOrd(m)));
                    }
                }
                Sorted::All(all) => {
                    if all.len() >= MAX_SORT {
                        *sh.error.lock().unwrap() = Some(format!(
                            "ORDER BY sin LIMIT admite hasta {} resultados; añade LIMIT (se ordena con memoria acotada)",
                            MAX_SORT
                        ));
                        ctl.cancel.store(true, Ordering::Relaxed);
                        return;
                    }
                    all.push((k, m));
                }
            }
        }
        if last.elapsed() >= Duration::from_millis(50) {
            last = Instant::now();
            on_update();
        }
    });
    let Some((rec, matched, _)) = r else { return };
    sh.records.store(rec, Ordering::Relaxed);
    let mut out: Vec<(SortKey, Match)> = match sorted {
        Sorted::Top(h, _) => h.into_iter().map(|(k, m)| (k, m.0)).collect(),
        Sorted::All(v) => v,
    };
    out.sort_by(|a, b| a.0.cmp(&b.0));
    let ms: Vec<Match> = out
        .into_iter()
        .skip(plan.offset as usize)
        .take(
            plan.limit
                .map_or(usize::MAX, |l| l as usize)
                .min(limit_store),
        )
        .map(|(_, m)| m)
        .collect();
    if plan.limit.is_some() {
        sh.matched.store(ms.len() as u64, Ordering::Relaxed);
    } else {
        sh.matched.store(matched, Ordering::Relaxed);
    }
    deliver(ms);
}

impl FilterJob {
    /// Runs `filter` in the background, delivering at most
    /// [`MAX_STORED_MATCHES`] matches (see [`FilterJob::spawn_with_limit`]).
    pub fn spawn<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        filter: Arc<Filter>,
        on_update: impl Fn() + Send + 'static,
    ) -> FilterJob {
        FilterJob::spawn_with_limit(src, layout, filter, MAX_STORED_MATCHES, on_update)
    }

    /// Like [`FilterJob::spawn`], delivering at most `limit` matches through
    /// [`poll_matches`](FilterJob::poll_matches) (the channel never holds
    /// more, even if nobody polls); [`matched`](FilterJob::matched) keeps
    /// counting.
    pub fn spawn_with_limit<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        filter: Arc<Filter>,
        limit: usize,
        on_update: impl Fn() + Send + 'static,
    ) -> FilterJob {
        FilterJob::spawn_plan_with_limit(
            src,
            layout,
            Arc::new(Plan::filter(filter)),
            limit,
            on_update,
        )
    }

    /// Runs a whole query plan in the background.
    pub fn spawn_plan<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        plan: Arc<Plan>,
        on_update: impl Fn() + Send + 'static,
    ) -> FilterJob {
        FilterJob::spawn_plan_with_limit(src, layout, plan, MAX_STORED_MATCHES, on_update)
    }

    fn spawn_plan_with_limit<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        plan: Arc<Plan>,
        limit: usize,
        on_update: impl Fn() + Send + 'static,
    ) -> FilterJob {
        let shared = Arc::new(FilterShared {
            ctl: Control::default(),
            records: AtomicU64::new(0),
            matched: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            too_deep: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            limited: AtomicBool::new(false),
            elapsed: Mutex::new(None),
            table: Mutex::new(None),
            error: Mutex::new(None),
            folded: AtomicU64::new(0),
        });
        let (tx, rx) = mpsc::channel();
        let sh = shared.clone();
        let ordered = !plan.order.is_empty();
        thread::spawn(move || {
            let t0 = Instant::now();
            execute(
                &*src,
                &layout,
                &plan,
                &sh,
                limit,
                |batch| {
                    let _ = tx.send(batch);
                },
                &on_update,
            );
            *sh.elapsed.lock().unwrap() = Some(t0.elapsed());
            sh.finished.store(true, Ordering::Release);
            on_update();
        });
        FilterJob {
            shared,
            rx,
            ordered,
        }
    }

    /// Matches found since the last call (file order, or ORDER BY order).
    pub fn poll_matches(&self) -> Vec<Match> {
        let mut out = Vec::new();
        while let Ok(v) = self.rx.try_recv() {
            out.extend(v);
        }
        out
    }

    /// Matches counted (with LIMIT: delivered; aggregates: result rows).
    pub fn matched(&self) -> u64 {
        self.shared.matched.load(Ordering::Relaxed)
    }

    /// Records that could not be read.
    pub fn errors(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }

    /// Records skipped because they nest too deeply (not counted as invalid).
    pub fn too_deep(&self) -> u64 {
        self.shared.too_deep.load(Ordering::Relaxed)
    }

    /// Records examined, once finished (`None` while running, when whole
    /// stretches were skipped by the literal pre-filter, or after LIMIT).
    pub fn records(&self) -> Option<u64> {
        let r = self.shared.records.load(Ordering::Relaxed);
        (self.is_finished() && r != u64::MAX && !self.limit_reached()).then_some(r)
    }

    pub fn progress(&self) -> f32 {
        self.shared.ctl.progress()
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::Acquire)
    }

    /// Stopped by the user (not by reaching LIMIT).
    pub fn was_cancelled(&self) -> bool {
        self.shared.ctl.cancelled() && !self.limit_reached()
    }

    /// LIMIT was reached and the scan stopped early.
    pub fn limit_reached(&self) -> bool {
        self.shared.limited.load(Ordering::Relaxed)
    }

    /// Results come in ORDER BY order (all at the end).
    pub fn is_ordered(&self) -> bool {
        self.ordered
    }

    /// Records that matched the WHERE of an aggregate query.
    pub fn folded(&self) -> u64 {
        self.shared.folded.load(Ordering::Relaxed)
    }

    /// The table of a grouped / aggregate query, once finished.
    pub fn table(&self) -> Option<AggTable> {
        self.shared.table.lock().unwrap().clone()
    }

    /// Why the plan could not run (e.g. ORDER BY over too many results).
    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }

    pub fn elapsed(&self) -> Option<Duration> {
        *self.shared.elapsed.lock().unwrap()
    }

    pub fn cancel(&self) {
        self.shared.ctl.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for FilterJob {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// All matches of `filter`, on the calling thread (tests, small files).
pub fn collect_matches<S: Source + ?Sized>(
    src: &S,
    layout: &Layout,
    filter: &Filter,
) -> Vec<Match> {
    let mut out = Vec::new();
    let plan = Plan {
        filter: Some(Arc::new(
            Filter::new(filter.expr().clone()).expect("compiled before"),
        )),
        ..Plan::default()
    };
    drive_plan(
        src,
        layout,
        &plan,
        &Control::default(),
        None,
        false,
        |v, _| out.extend(v.into_iter().map(|(m, _, _)| m)),
    );
    out
}

/// Result of [`run_plan`].
#[derive(Debug, Default)]
pub struct PlanResult {
    pub matches: Vec<Match>,
    pub matched: u64,
    pub records: Option<u64>,
    pub table: Option<AggTable>,
    pub error: Option<String>,
    pub limit_reached: bool,
}

/// Runs a plan on the calling thread (tests, tools).
pub fn run_plan<S: Source + ?Sized>(src: &S, layout: &Layout, plan: &Plan) -> PlanResult {
    let sh = FilterShared {
        ctl: Control::default(),
        records: AtomicU64::new(0),
        matched: AtomicU64::new(0),
        errors: AtomicU64::new(0),
        too_deep: AtomicU64::new(0),
        finished: AtomicBool::new(false),
        limited: AtomicBool::new(false),
        elapsed: Mutex::new(None),
        table: Mutex::new(None),
        error: Mutex::new(None),
        folded: AtomicU64::new(0),
    };
    let mut matches = Vec::new();
    execute(
        src,
        layout,
        plan,
        &sh,
        MAX_STORED_MATCHES,
        |b| matches.extend(b),
        &|| {},
    );
    let limited = sh.limited.load(Ordering::Relaxed);
    let rec = sh.records.load(Ordering::Relaxed);
    PlanResult {
        matched: sh.matched.load(Ordering::Relaxed),
        records: (!limited && rec != u64::MAX).then_some(rec),
        table: sh.table.into_inner().unwrap(),
        error: sh.error.into_inner().unwrap(),
        limit_reached: limited,
        matches,
    }
}

/// Output format of an export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    /// `[` records separated by `,\n` `]`, JSON records verbatim (CSV / SQL
    /// rows and projections as objects).
    JsonArray,
    /// One minified record (or object) per line.
    JsonLines,
    /// Comma-separated with a header row (RFC 4180 quoting).
    Csv,
    /// Tab-separated with a header row.
    Tsv,
    /// One `INSERT INTO … VALUES (…);` per record.
    SqlInsert,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::JsonArray => "json",
            ExportFormat::JsonLines => "jsonl",
            ExportFormat::Csv => "csv",
            ExportFormat::Tsv => "tsv",
            ExportFormat::SqlInsert => "sql",
        }
    }

    /// Spanish name.
    pub fn label(self) -> &'static str {
        match self {
            ExportFormat::JsonArray => "array JSON",
            ExportFormat::JsonLines => "JSON Lines",
            ExportFormat::Csv => "CSV",
            ExportFormat::Tsv => "TSV",
            ExportFormat::SqlInsert => "INSERT SQL",
        }
    }
}

struct ExportShared {
    ctl: Control,
    written: AtomicU64,
    result: Mutex<Option<io::Result<u64>>>,
}

/// Writes the records matching a filter to a file, streamed in file order.
pub struct ExportJob {
    shared: Arc<ExportShared>,
    pub path: PathBuf,
}

fn csv_field(s: &str, delim: u8, out: &mut Vec<u8>) {
    let needs = s
        .bytes()
        .any(|c| c == delim || c == b'"' || c == b'\n' || c == b'\r')
        || s.starts_with(' ')
        || s.ends_with(' ');
    if needs {
        out.push(b'"');
        out.extend_from_slice(s.replace('"', "\"\"").as_bytes());
        out.push(b'"');
    } else {
        out.extend_from_slice(s.as_bytes());
    }
}

/// Writes records in one [`ExportFormat`].
struct RecordWriter<'l> {
    format: ExportFormat,
    layout: &'l Layout,
    reader: Reader<'l>,
    plan: &'l Plan,
    need: Need,
    /// Output columns of CSV / SQL exports.
    header: Vec<String>,
    table: String,
    n: u64,
    line: Vec<u8>,
}

impl<'l> RecordWriter<'l> {
    fn new(
        layout: &'l Layout,
        plan: &'l Plan,
        format: ExportFormat,
    ) -> io::Result<RecordWriter<'l>> {
        let mut need = Need::default();
        for c in &plan.columns {
            need.add(&c.path);
        }
        let reader = if plan.columns.is_empty() {
            Reader::all(layout)
        } else {
            Reader::new(layout, &need)
        };
        let header: Vec<String> = if !plan.columns.is_empty() {
            plan.columns.iter().map(|c| c.label.clone()).collect()
        } else {
            layout_columns(layout)
                .map(|c| c.to_vec())
                .unwrap_or_default()
        };
        let tabular_out = matches!(
            format,
            ExportFormat::Csv | ExportFormat::Tsv | ExportFormat::SqlInsert
        );
        if tabular_out && header.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "para exportar JSON como CSV o SQL indica las columnas (SELECT col1, col2 …)",
            ));
        }
        let table = plan
            .table
            .clone()
            .or_else(|| {
                layout
                    .sql()
                    .and_then(|(s, t)| s.tables.get(t).map(|t| t.name.clone()))
            })
            .unwrap_or_else(|| "datos".to_string());
        Ok(RecordWriter {
            format,
            layout,
            reader,
            plan,
            need,
            header,
            table,
            n: 0,
            line: Vec::new(),
        })
    }

    fn start(&mut self, w: &mut dyn Write) -> io::Result<()> {
        match self.format {
            ExportFormat::JsonArray => w.write_all(b"[\n"),
            ExportFormat::Csv | ExportFormat::Tsv => {
                let d = if self.format == ExportFormat::Csv {
                    b','
                } else {
                    b'\t'
                };
                let mut l = Vec::new();
                for (i, h) in self.header.iter().enumerate() {
                    if i > 0 {
                        l.push(d);
                    }
                    csv_field(h, d, &mut l);
                }
                l.push(b'\n');
                w.write_all(&l)
            }
            _ => Ok(()),
        }
    }

    fn finish(&mut self, w: &mut dyn Write) -> io::Result<()> {
        if self.format == ExportFormat::JsonArray {
            w.write_all(if self.n > 0 { b"\n]\n" } else { b"]\n" })?;
        }
        Ok(())
    }

    /// The record as (column, value) pairs (`None` for verbatim JSON).
    fn values<'a>(
        &'a self,
        bytes: &'a [u8],
        meta: u32,
    ) -> Option<Vec<(Cow<'a, str>, Option<JVal<'a>>)>> {
        if !self.plan.columns.is_empty() {
            let v = self.reader.value(bytes, meta, &self.need).ok()?;
            return Some(
                project(&self.plan.columns, &v)
                    .into_iter()
                    .map(|(k, v)| (Cow::Owned(k), v))
                    .collect(),
            );
        }
        match self.reader.fields(bytes, meta)? {
            Ok(f) => Some(f.into_iter().map(|(k, v)| (k, Some(v))).collect()),
            Err(_) => Some(Vec::new()),
        }
    }

    fn write(&mut self, bytes: &[u8], meta: u32, w: &mut dyn Write) -> io::Result<()> {
        self.line.clear();
        let mut line = std::mem::take(&mut self.line);
        let raw_ok = self.plan.columns.is_empty();
        match self.format {
            ExportFormat::JsonArray | ExportFormat::JsonLines => {
                if self.n > 0 && self.format == ExportFormat::JsonArray {
                    line.extend_from_slice(b",\n");
                }
                match self.values(bytes, meta) {
                    None if self.format == ExportFormat::JsonArray => line.extend_from_slice(bytes),
                    None => minify(bytes, &mut line),
                    Some(vals) => {
                        let obj = JVal::Obj(
                            vals.into_iter()
                                .map(|(k, v)| (k, v.unwrap_or(JVal::Null)))
                                .collect(),
                            0,
                        );
                        let mut s = String::new();
                        write_json(&obj, &mut s);
                        line.extend_from_slice(s.as_bytes());
                    }
                }
                if self.format == ExportFormat::JsonLines {
                    line.push(b'\n');
                }
            }
            ExportFormat::Csv | ExportFormat::Tsv => {
                let d = if self.format == ExportFormat::Csv {
                    b','
                } else {
                    b'\t'
                };
                let verbatim = raw_ok
                    && self
                        .layout
                        .csv()
                        .is_some_and(|c| c.dialect.delimiter == d && c.dialect.quote == b'"');
                if verbatim {
                    line.extend_from_slice(bytes);
                } else {
                    let vals = self.values(bytes, meta).unwrap_or_default();
                    for (i, h) in self.header.iter().enumerate() {
                        if i > 0 {
                            line.push(d);
                        }
                        let v = vals
                            .iter()
                            .find(|(k, _)| k == h)
                            .and_then(|(_, v)| v.as_ref());
                        if let Some(v) = v {
                            if !matches!(v, JVal::Null) {
                                csv_field(&crate::records::display(v), d, &mut line);
                            }
                        }
                    }
                }
                line.push(b'\n');
            }
            ExportFormat::SqlInsert => {
                let dialect = self
                    .layout
                    .sql()
                    .map_or(crate::sql::SqlDialect::Generic, |(s, _)| s.dialect);
                let mut s = format!(
                    "INSERT INTO {} (",
                    crate::sql::sql_ident(&self.table, dialect)
                );
                // INSERT tuples of the dump are copied verbatim.
                let verbatim = raw_ok && meta & 1 == 0 && self.layout.sql().is_some();
                if verbatim {
                    let (sql, _) = self.layout.sql().unwrap();
                    let names = sql
                        .colset_of(meta)
                        .map(|c| c.names.clone())
                        .unwrap_or_default();
                    if names.is_empty() {
                        s.truncate(s.len() - 2);
                        s.push_str(" VALUES ");
                    } else {
                        s.push_str(
                            &names
                                .iter()
                                .map(|n| crate::sql::sql_ident(n, dialect))
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                        s.push_str(") VALUES ");
                    }
                    line.extend_from_slice(s.as_bytes());
                    line.extend_from_slice(bytes);
                    line.extend_from_slice(b";\n");
                } else {
                    let vals = self.values(bytes, meta).unwrap_or_default();
                    s.push_str(
                        &self
                            .header
                            .iter()
                            .map(|n| crate::sql::sql_ident(n, dialect))
                            .collect::<Vec<_>>()
                            .join(", "),
                    );
                    s.push_str(") VALUES (");
                    for (i, h) in self.header.iter().enumerate() {
                        if i > 0 {
                            s.push_str(", ");
                        }
                        match vals
                            .iter()
                            .find(|(k, _)| k == h)
                            .and_then(|(_, v)| v.as_ref())
                        {
                            Some(v) => crate::sql::sql_literal(v, &mut s),
                            None => s.push_str("NULL"),
                        }
                    }
                    s.push_str(");\n");
                    line.extend_from_slice(s.as_bytes());
                }
            }
        }
        let r = w.write_all(&line);
        self.line = line;
        r?;
        self.n += 1;
        Ok(())
    }
}

/// Streams the records of `src` matching `filter` into `out`.
pub fn export_to<S: Source + ?Sized, W: Write>(
    src: &S,
    layout: &Layout,
    filter: &Filter,
    format: ExportFormat,
    ctl: &Control,
    written: &AtomicU64,
    out: W,
) -> io::Result<u64> {
    let plan = Plan {
        filter: Some(Arc::new(
            Filter::new(filter.expr().clone()).map_err(|e| io::Error::other(e.to_string()))?,
        )),
        ..Plan::default()
    };
    export_plan(src, layout, &plan, None, format, ctl, written, out)
}

/// Writes the records of a plan: the given (ordered / limited) matches, or
/// every match streamed in file order.
#[allow(clippy::too_many_arguments)]
pub fn export_plan<S: Source + ?Sized, W: Write>(
    src: &S,
    layout: &Layout,
    plan: &Plan,
    matches: Option<&[Match]>,
    format: ExportFormat,
    ctl: &Control,
    written: &AtomicU64,
    out: W,
) -> io::Result<u64> {
    let layout = plan_layout(layout, plan).map_err(io::Error::other)?;
    let layout: &Layout = &layout;
    let mut w = BufWriter::with_capacity(4 << 20, out);
    let mut rw = RecordWriter::new(layout, plan, format)?;
    rw.start(&mut w)?;
    let mut err: Option<io::Error> = None;
    match matches {
        Some(ms) => {
            ctl.reset(ms.len() as u64);
            for m in ms {
                if ctl.cancelled() {
                    break;
                }
                let bytes = src.read(m.range.clone());
                if let Err(e) = rw.write(&bytes, m.meta, &mut w) {
                    err = Some(e);
                    break;
                }
                written.store(rw.n, Ordering::Relaxed);
                ctl.done.fetch_add(1, Ordering::Relaxed);
            }
        }
        None => {
            let r = drive_plan(src, layout, plan, ctl, None, true, |v, _| {
                for (m, bytes, _) in v {
                    if err.is_some() {
                        return;
                    }
                    let bytes = bytes.unwrap_or_default();
                    match rw.write(&bytes, m.meta, &mut w) {
                        Ok(()) => written.store(rw.n, Ordering::Relaxed),
                        Err(e) => {
                            err = Some(e);
                            ctl.cancel.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
            if r.is_none() && err.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "exportación cancelada",
                ));
            }
        }
    }
    if let Some(e) = err {
        return Err(e);
    }
    if ctl.cancelled() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "exportación cancelada",
        ));
    }
    rw.finish(&mut w)?;
    w.flush()?;
    Ok(rw.n)
}

impl ExportJob {
    pub fn spawn<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        filter: Arc<Filter>,
        format: ExportFormat,
        path: PathBuf,
        on_update: impl Fn() + Send + 'static,
    ) -> ExportJob {
        ExportJob::spawn_plan(
            src,
            layout,
            Arc::new(Plan::filter(filter)),
            None,
            format,
            path,
            on_update,
        )
    }

    /// Exports a plan's results: `matches` when they were ordered / limited
    /// (written in that order), otherwise every match in file order.
    pub fn spawn_plan<S: Source + 'static>(
        src: Arc<S>,
        layout: Arc<Layout>,
        plan: Arc<Plan>,
        matches: Option<Arc<Vec<Match>>>,
        format: ExportFormat,
        path: PathBuf,
        on_update: impl Fn() + Send + 'static,
    ) -> ExportJob {
        let shared = Arc::new(ExportShared {
            ctl: Control::default(),
            written: AtomicU64::new(0),
            result: Mutex::new(None),
        });
        let sh = shared.clone();
        let p = path.clone();
        thread::spawn(move || {
            let r = File::create(&p).and_then(|f| {
                export_plan(
                    &*src,
                    &layout,
                    &plan,
                    matches.as_deref().map(|v| v.as_slice()),
                    format,
                    &sh.ctl,
                    &sh.written,
                    f,
                )
            });
            if r.is_err() {
                let _ = std::fs::remove_file(&p);
            }
            *sh.result.lock().unwrap() = Some(r);
            on_update();
        });
        ExportJob { shared, path }
    }

    /// Records written so far.
    pub fn written(&self) -> u64 {
        self.shared.written.load(Ordering::Relaxed)
    }

    pub fn progress(&self) -> f32 {
        self.shared.ctl.progress()
    }

    /// The outcome once finished (records written).
    pub fn take_result(&self) -> Option<io::Result<u64>> {
        self.shared.result.lock().unwrap().take()
    }

    pub fn cancel(&self) {
        self.shared.ctl.cancel.store(true, Ordering::Relaxed);
    }
}
