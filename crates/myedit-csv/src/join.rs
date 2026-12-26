//! Join of two CSV documents on key columns (inner, left, right, full),
//! writing a new CSV document.
//!
//! Sort-merge join with bounded memory: both sides are sorted by their key
//! values with the external merge sort, then merged. The rows of one key on
//! the right are buffered in memory up to [`GROUP_MEM`] bytes and spilled
//! to a temp file beyond, so many-to-many keys of any size work. The output
//! is in key order.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};

use myedit_core::Snapshot;
use myedit_json::CsvDialect;

use crate::extsort::{cmp_keys, Entry, ExtSorter, Key, KeyOrder, SortConfig, Sorted};
use crate::record::{for_each_record, format_record, record_values, Row};
use crate::CsvError;

/// Right-side rows of one key kept in memory before spilling.
pub const GROUP_MEM: usize = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl JoinKind {
    pub const ALL: [JoinKind; 4] = [
        JoinKind::Inner,
        JoinKind::Left,
        JoinKind::Right,
        JoinKind::Full,
    ];

    pub fn label(self) -> &'static str {
        match self {
            JoinKind::Inner => "Interna (solo coincidencias)",
            JoinKind::Left => "Izquierda (todas las del documento actual)",
            JoinKind::Right => "Derecha (todas las del otro documento)",
            JoinKind::Full => "Completa (todas)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JoinSpec {
    pub left_keys: Vec<usize>,
    pub right_keys: Vec<usize>,
    pub kind: JoinKind,
    pub ignore_case: bool,
}

/// One side: its rows sorted by key, its header and width.
struct Side {
    sorted: Sorted,
    header: Vec<String>,
    width: usize,
}

fn side(
    snap: &Snapshot,
    d: &CsvDialect,
    keys: &[usize],
    ignore_case: bool,
    cfg: &SortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
) -> Result<Side, CsvError> {
    let mut sorter = ExtSorter::new(vec![KeyOrder::default(); keys.len()], cfg.clone());
    let mut header = Vec::new();
    let mut width = 0;
    let mut row = Row::default();
    let mut err = None;
    let done = for_each_record(snap, 0..snap.len(), d, cancel, progress, |r| {
        if r.bytes.is_empty() {
            return true;
        }
        row.load(&r, d);
        width = width.max(row.len());
        if row.header {
            header = row.values(d);
            return true;
        }
        let k = keys
            .iter()
            .map(|&c| {
                let v = row.value(c, d);
                if ignore_case {
                    Key::Text(v.to_lowercase())
                } else {
                    Key::Text(v.into_owned())
                }
            })
            .collect();
        if let Err(e) = sorter.push(Entry {
            keys: k,
            seq: r.index,
            payload: r.bytes.to_vec(),
        }) {
            err = Some(e);
            return false;
        }
        true
    })?;
    if let Some(e) = err {
        return Err(e.into());
    }
    if !done {
        return Err(CsvError::cancelled());
    }
    if header.is_empty() {
        header = (1..=width).map(|i| format!("Columna {i}")).collect();
    }
    Ok(Side {
        sorted: sorter.finish()?,
        header,
        width,
    })
}

/// The right rows of one key: in memory, then in a temp file.
struct Group {
    mem: Vec<Vec<u8>>,
    bytes: usize,
    file: Option<(PathBuf, BufWriter<File>)>,
    count: u64,
}

impl Group {
    fn new() -> Group {
        Group {
            mem: Vec::new(),
            bytes: 0,
            file: None,
            count: 0,
        }
    }

    fn clear(&mut self) {
        self.mem.clear();
        self.bytes = 0;
        if let Some((p, _)) = self.file.take() {
            let _ = fs::remove_file(p);
        }
        self.count = 0;
    }

    fn push(&mut self, rec: Vec<u8>, tmp: &std::path::Path) -> std::io::Result<()> {
        self.count += 1;
        if self.file.is_none() && self.bytes + rec.len() <= GROUP_MEM {
            self.bytes += rec.len();
            self.mem.push(rec);
            return Ok(());
        }
        if self.file.is_none() {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let p = tmp.join(format!("myedit-join-{}-{n}.tmp", std::process::id()));
            self.file = Some((p.clone(), BufWriter::new(File::create(&p)?)));
        }
        let (_, w) = self.file.as_mut().expect("set");
        w.write_all(&(rec.len() as u64).to_le_bytes())?;
        w.write_all(&rec)
    }

    fn for_each(&mut self, mut f: impl FnMut(&[u8]) -> std::io::Result<()>) -> std::io::Result<()> {
        for r in &self.mem {
            f(r)?;
        }
        if let Some((p, w)) = &mut self.file {
            w.flush()?;
            let mut r = BufReader::new(File::open(&*p)?);
            let mut len = [0u8; 8];
            let mut buf = Vec::new();
            loop {
                match r.read_exact(&mut len) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                    Err(e) => return Err(e),
                }
                buf.resize(u64::from_le_bytes(len) as usize, 0);
                r.read_exact(&mut buf)?;
                f(&buf)?;
            }
        }
        Ok(())
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Joins `left` and `right` into `out` (CSV with the left dialect). The
/// output columns are the left ones then the right ones without its key
/// columns; rows present only on the right get their key values in the
/// left key columns. Returns the number of output rows.
#[allow(clippy::too_many_arguments)]
pub fn join(
    left: &Snapshot,
    ld: &CsvDialect,
    right: &Snapshot,
    rd: &CsvDialect,
    spec: &JoinSpec,
    cfg: SortConfig,
    cancel: Option<&AtomicBool>,
    progress: Option<&AtomicU64>,
    out: &mut dyn Write,
) -> Result<u64, CsvError> {
    if spec.left_keys.is_empty() || spec.left_keys.len() != spec.right_keys.len() {
        return Err(CsvError::new(
            "Elige las mismas columnas clave en los dos documentos",
        ));
    }
    let mut l = side(
        left,
        ld,
        &spec.left_keys,
        spec.ignore_case,
        &cfg,
        cancel,
        progress,
    )?;
    let mut r = side(
        right,
        rd,
        &spec.right_keys,
        spec.ignore_case,
        &cfg,
        cancel,
        None,
    )?;
    let ords = vec![KeyOrder::default(); spec.left_keys.len()];
    let r_keep: Vec<usize> = (0..r.width)
        .filter(|c| !spec.right_keys.contains(c))
        .collect();
    let eol = "\r\n";
    let mut head = l.header.clone();
    head.resize(l.width, String::new());
    head.extend(
        r_keep
            .iter()
            .map(|&c| r.header.get(c).cloned().unwrap_or_default()),
    );
    write!(out, "{}{eol}", format_record(&head, ld))?;
    let lw = l.width;
    let emit = |lv: Option<Vec<String>>,
                rv: Option<&[String]>,
                out: &mut dyn Write|
     -> std::io::Result<()> {
        let mut cells = match lv {
            Some(mut v) => {
                v.resize(lw, String::new());
                v
            }
            None => {
                let mut v = vec![String::new(); lw];
                if let Some(rv) = rv {
                    for (i, &lk) in spec.left_keys.iter().enumerate() {
                        if lk < lw {
                            v[lk] = rv.get(spec.right_keys[i]).cloned().unwrap_or_default();
                        }
                    }
                }
                v
            }
        };
        for &c in &r_keep {
            cells.push(rv.and_then(|v| v.get(c).cloned()).unwrap_or_default());
        }
        write!(out, "{}{eol}", format_record(&cells, ld))
    };
    let tmp = cfg.tmp_dir.clone();
    let mut rows = 0u64;
    let mut ln = l.sorted.next_entry()?;
    let mut rn = r.sorted.next_entry()?;
    let mut group = Group::new();
    loop {
        if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed)) {
            return Err(CsvError::cancelled());
        }
        match (&ln, &rn) {
            (None, None) => break,
            (Some(le), None) => {
                if matches!(spec.kind, JoinKind::Left | JoinKind::Full) {
                    emit(Some(record_values(&le.payload, ld)), None, out)?;
                    rows += 1;
                }
                ln = l.sorted.next_entry()?;
            }
            (None, Some(re)) => {
                if matches!(spec.kind, JoinKind::Right | JoinKind::Full) {
                    emit(None, Some(&record_values(&re.payload, rd)), out)?;
                    rows += 1;
                }
                rn = r.sorted.next_entry()?;
            }
            (Some(le), Some(re)) => match cmp_keys(&le.keys, &re.keys, &ords) {
                std::cmp::Ordering::Less => {
                    if matches!(spec.kind, JoinKind::Left | JoinKind::Full) {
                        emit(Some(record_values(&le.payload, ld)), None, out)?;
                        rows += 1;
                    }
                    ln = l.sorted.next_entry()?;
                }
                std::cmp::Ordering::Greater => {
                    if matches!(spec.kind, JoinKind::Right | JoinKind::Full) {
                        emit(None, Some(&record_values(&re.payload, rd)), out)?;
                        rows += 1;
                    }
                    rn = r.sorted.next_entry()?;
                }
                std::cmp::Ordering::Equal => {
                    let key = re.keys.clone();
                    group.clear();
                    while let Some(e) = rn.take() {
                        if cmp_keys(&e.keys, &key, &ords).is_ne() {
                            rn = Some(e);
                            break;
                        }
                        group.push(e.payload, &tmp)?;
                        rn = r.sorted.next_entry()?;
                    }
                    while let Some(e) = ln.take() {
                        if cmp_keys(&e.keys, &key, &ords).is_ne() {
                            ln = Some(e);
                            break;
                        }
                        let lv = record_values(&e.payload, ld);
                        group.for_each(|rec| {
                            emit(Some(lv.clone()), Some(&record_values(rec, rd)), out)?;
                            rows += 1;
                            Ok(())
                        })?;
                        ln = l.sorted.next_entry()?;
                    }
                }
            },
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use myedit_core::Document;

    fn run(kind: JoinKind) -> String {
        let mut a = Document::from_text("id,name\n1,Ana\n2,Luis\n3,Eva\n2,Luisa\n");
        let mut b = Document::from_text("cid;city\n2;Madrid\n4;Lugo\n2;Toledo\n");
        let (sa, sb) = (a.snapshot(), b.snapshot());
        let semi = CsvDialect {
            delimiter: b';',
            ..CsvDialect::default()
        };
        let mut out = Vec::new();
        join(
            &sa,
            &CsvDialect::default(),
            &sb,
            &semi,
            &JoinSpec {
                left_keys: vec![0],
                right_keys: vec![0],
                kind,
                ignore_case: false,
            },
            SortConfig {
                mem_limit: 16,
                ..SortConfig::default()
            },
            None,
            None,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap().replace("\r\n", "\n")
    }

    #[test]
    fn join_kinds() {
        assert_eq!(
            run(JoinKind::Inner),
            "id,name,city\n2,Luis,Madrid\n2,Luis,Toledo\n2,Luisa,Madrid\n2,Luisa,Toledo\n"
        );
        assert_eq!(
            run(JoinKind::Left),
            "id,name,city\n1,Ana,\n2,Luis,Madrid\n2,Luis,Toledo\n2,Luisa,Madrid\n2,Luisa,Toledo\n3,Eva,\n"
        );
        assert_eq!(
            run(JoinKind::Right),
            "id,name,city\n2,Luis,Madrid\n2,Luis,Toledo\n2,Luisa,Madrid\n2,Luisa,Toledo\n4,,Lugo\n"
        );
        assert_eq!(run(JoinKind::Full).lines().count(), 8);
    }
}
