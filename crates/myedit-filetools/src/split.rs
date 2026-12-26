//! Splits a file into parts by number of lines, size, number of parts or
//! separator line, streaming with bounded memory and keeping the encoding.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use myedit_core::Encoding;
use regex::Regex;

use crate::common::{decode_to_utf8_vec, msg, sniff, Progress, ToolError, ToolResult};
use crate::lines::{align_cut, LineReader, Piece, Unit};

/// Where the line that matches a separator goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SepPlace {
    /// It is the first line of the new part.
    StartsPart,
    /// It is the last line of the part that ends there.
    EndsPart,
    /// It is dropped.
    Discard,
}

#[derive(Clone, Debug)]
pub enum SplitMode {
    /// At most this many lines per part.
    Lines(u64),
    /// At most this many bytes per part.
    Size(u64),
    /// This many parts of about the same size.
    Parts(u32),
    /// A line matching `pattern` (text or regular expression) separates parts.
    Separator {
        pattern: String,
        regex: bool,
        case_sensitive: bool,
        place: SepPlace,
    },
}

#[derive(Clone, Debug)]
pub struct SplitOptions {
    pub input: PathBuf,
    pub out_dir: PathBuf,
    /// Tokens: `{nombre}` (file name without extension), `{n}` (part
    /// number), `{ext}` (extension with its dot).
    pub name_pattern: String,
    pub mode: SplitMode,
    /// Digits of `{n}` (0 = automatic).
    pub pad: usize,
    /// Cut only between lines (size and parts modes).
    pub respect_lines: bool,
    /// Write the BOM of the original in every part, not only the first.
    pub bom_every_part: bool,
    pub overwrite: bool,
}

impl SplitOptions {
    pub fn new(input: PathBuf, out_dir: PathBuf, mode: SplitMode) -> Self {
        SplitOptions {
            input,
            out_dir,
            name_pattern: DEFAULT_PATTERN.into(),
            mode,
            pad: 0,
            respect_lines: true,
            bom_every_part: false,
            overwrite: false,
        }
    }
}

#[derive(Debug, Default)]
pub struct SplitReport {
    pub parts: Vec<PathBuf>,
    pub bytes: u64,
}

pub const DEFAULT_PATTERN: &str = "{nombre}_{n}{ext}";

/// Name of part `n` (1-based).
pub fn part_name(pattern: &str, input: &Path, n: u64, pad: usize) -> String {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = input
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    let num = format!("{n:0pad$}");
    let pat = if pattern.trim().is_empty() {
        DEFAULT_PATTERN
    } else {
        pattern
    };
    let mut s = pat
        .replace("{nombre}", &stem)
        .replace("{name}", &stem)
        .replace("{ext}", &ext)
        .replace("{n}", &num);
    if !pat.contains("{n}") {
        s.push_str(&format!("_{num}"));
    }
    s
}

struct Writer<'a> {
    opts: &'a SplitOptions,
    bom: &'a [u8],
    pad: usize,
    cur: Option<BufWriter<File>>,
    cur_bytes: u64,
    cur_lines: u64,
    parts: Vec<PathBuf>,
}

impl Writer<'_> {
    fn open_next(&mut self) -> ToolResult<()> {
        let n = self.parts.len() as u64 + 1;
        let name = part_name(&self.opts.name_pattern, &self.opts.input, n, self.pad);
        if name.contains(['/', '\\']) {
            return msg("El patrón de nombre no puede contener separadores de carpeta");
        }
        let path = self.opts.out_dir.join(name);
        if !self.opts.overwrite && path.exists() {
            return msg(format!("Ya existe «{}»", path.display()));
        }
        // Never through a link someone left with that name.
        let f = if self.opts.overwrite {
            crate::create_fresh(&path)?
        } else {
            File::create_new(&path)?
        };
        self.parts.push(path);
        let mut w = BufWriter::with_capacity(1 << 20, f);
        if !self.bom.is_empty() && (n == 1 || self.opts.bom_every_part) {
            w.write_all(self.bom)?;
        }
        self.cur = Some(w);
        self.cur_bytes = 0;
        self.cur_lines = 0;
        Ok(())
    }

    fn close(&mut self) -> ToolResult<()> {
        if let Some(mut w) = self.cur.take() {
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> ToolResult<()> {
        if self.cur.is_none() {
            self.open_next()?;
        }
        if let Some(w) = &mut self.cur {
            w.write_all(data)?;
        }
        self.cur_bytes += data.len() as u64;
        Ok(())
    }

    fn has_data(&self) -> bool {
        self.cur.is_some() && self.cur_bytes > 0
    }

    /// 1-based number of the part the next write goes to.
    fn current_index(&self) -> u64 {
        if self.cur.is_some() {
            self.parts.len() as u64
        } else {
            self.parts.len() as u64 + 1
        }
    }
}

fn digits(n: u64) -> usize {
    n.max(1).to_string().len()
}

/// Splits the input; on error or cancellation the parts written so far
/// are deleted.
pub fn split_file(opts: &SplitOptions, progress: &Progress) -> ToolResult<SplitReport> {
    let mut created = Vec::new();
    match run(opts, progress, &mut created) {
        Ok(r) => Ok(r),
        Err(e) => {
            for p in created {
                let _ = fs::remove_file(p);
            }
            Err(e)
        }
    }
}

fn run(
    opts: &SplitOptions,
    progress: &Progress,
    created: &mut Vec<PathBuf>,
) -> ToolResult<SplitReport> {
    match &opts.mode {
        SplitMode::Lines(0) | SplitMode::Size(0) | SplitMode::Parts(0) => {
            return msg("El valor debe ser mayor que cero")
        }
        _ => {}
    }
    fs::create_dir_all(&opts.out_dir)?;
    let in_canon = fs::canonicalize(&opts.input)?;
    let sn = sniff(&opts.input)?;
    let enc = sn.encoding;
    let unit = Unit::of(enc);
    let mut f = File::open(&opts.input)?;
    let len = f.metadata()?.len();
    let bom_len = sn.bom_len as u64;
    let bom: Vec<u8> = if sn.bom {
        let mut b = vec![0u8; sn.bom_len];
        f.read_exact(&mut b)?;
        b
    } else {
        Vec::new()
    };
    f.seek(SeekFrom::Start(bom_len))?;
    progress.set_total(len);
    progress.set_done(bom_len);
    let payload = len.saturating_sub(bom_len);

    let pad = if opts.pad > 0 {
        opts.pad
    } else {
        match &opts.mode {
            SplitMode::Parts(k) => digits(*k as u64),
            SplitMode::Lines(n) => digits(payload / (*n).max(1) + 1).max(3),
            SplitMode::Size(s) => digits(payload / (*s).max(1) + 1).max(3),
            SplitMode::Separator { .. } => 3,
        }
    };
    // Refuse to overwrite the input itself.
    for n in 1..=3u64 {
        let p = opts
            .out_dir
            .join(part_name(&opts.name_pattern, &opts.input, n, pad));
        if fs::canonicalize(&p).is_ok_and(|c| c == in_canon) {
            return msg("El nombre de las partes coincidiría con el archivo original");
        }
    }

    let sep: Option<Regex> = match &opts.mode {
        SplitMode::Separator {
            pattern,
            regex,
            case_sensitive,
            ..
        } => {
            if pattern.is_empty() {
                return msg("Escribe el separador");
            }
            let p = if *regex {
                pattern.clone()
            } else {
                regex::escape(pattern)
            };
            let p = if *case_sensitive {
                p
            } else {
                format!("(?i){p}")
            };
            let p = format!("(?m){p}");
            Some(Regex::new(&p).map_err(|e| ToolError::Msg(format!("Expresión no válida: {e}")))?)
        }
        _ => None,
    };

    let mut w = Writer {
        opts,
        bom: &bom,
        pad,
        cur: None,
        cur_bytes: 0,
        cur_lines: 0,
        parts: Vec::new(),
    };
    let mut rd = LineReader::new(f, unit);
    let mut cut_next = false; // separator "EndsPart": the next line opens a new part
    let result = (|| -> ToolResult<()> {
        loop {
            progress.check()?;
            let Some(p) = rd.next_piece()? else {
                return Ok(());
            };
            let consumed = rd.consumed();
            progress.set_done(bom_len + consumed);
            let piece_len = p.len();
            match &opts.mode {
                SplitMode::Lines(n) => {
                    if p.starts_line && w.cur_lines >= *n && w.has_data() {
                        w.close()?;
                    }
                    emit(&mut w, &rd, &p)?;
                }
                SplitMode::Size(limit) => {
                    let limit = *limit;
                    if opts.respect_lines {
                        if p.starts_line
                            && w.has_data()
                            && (w.cur_bytes + piece_len as u64 > limit || !p.ends_line)
                        {
                            w.close()?;
                        }
                        emit(&mut w, &rd, &p)?;
                    } else {
                        let data = rd.bytes(&p).to_vec();
                        let mut off = 0;
                        while off < data.len() {
                            let room = limit.saturating_sub(w.cur_bytes) as usize;
                            let rest = &data[off..];
                            if room >= rest.len() {
                                w.write(rest)?;
                                break;
                            }
                            let cut = align_cut(enc, rest, room);
                            if cut == 0 {
                                if w.has_data() {
                                    w.close()?;
                                    continue;
                                }
                                // A single character larger than the limit.
                                let one = align_cut(enc, rest, rest.len().min(4)).max(1);
                                w.write(&rest[..one])?;
                                off += one;
                            } else {
                                w.write(&rest[..cut])?;
                                off += cut;
                            }
                            w.close()?;
                        }
                        if p.ends_line {
                            w.cur_lines += 1;
                        }
                    }
                }
                SplitMode::Parts(k) => {
                    let k = *k as u64;
                    let boundary = |i: u64| payload * i / k;
                    let start = consumed - piece_len as u64;
                    if opts.respect_lines {
                        let idx = w.parts.len() as u64;
                        if p.starts_line && w.has_data() && idx < k && start >= boundary(idx) {
                            w.close()?;
                        }
                        emit(&mut w, &rd, &p)?;
                    } else {
                        let data = rd.bytes(&p).to_vec();
                        let mut off = 0usize;
                        let mut pos = start;
                        while off < data.len() {
                            let idx = w.current_index();
                            let b = if idx >= k { u64::MAX } else { boundary(idx) };
                            let room = b.saturating_sub(pos) as usize;
                            let rest = &data[off..];
                            if room >= rest.len() {
                                w.write(rest)?;
                                break;
                            }
                            if room == 0 {
                                w.close()?;
                                // Without an open part the next index is
                                // larger, so the loop makes progress.
                                if w.current_index() == idx {
                                    w.open_next()?;
                                }
                                continue;
                            }
                            let cut = align_cut(enc, rest, room);
                            let take = if cut == 0 {
                                align_cut(enc, rest, rest.len().min(4)).max(1)
                            } else {
                                cut
                            };
                            w.write(&rest[..take])?;
                            off += take;
                            pos += take as u64;
                            w.close()?;
                        }
                    }
                }
                SplitMode::Separator { place, .. } => {
                    let re = sep.as_ref().expect("separator regex");
                    if cut_next && p.starts_line {
                        w.close()?;
                        cut_next = false;
                    }
                    let is_sep = p.starts_line && line_matches(re, rd.bytes(&p), enc);
                    if is_sep {
                        match place {
                            SepPlace::StartsPart => {
                                if w.has_data() {
                                    w.close()?;
                                }
                                emit(&mut w, &rd, &p)?;
                            }
                            SepPlace::EndsPart => {
                                emit(&mut w, &rd, &p)?;
                                if p.ends_line {
                                    cut_next = true;
                                }
                            }
                            SepPlace::Discard => {
                                if w.has_data() {
                                    w.close()?;
                                }
                            }
                        }
                    } else {
                        emit(&mut w, &rd, &p)?;
                    }
                }
            }
        }
    })();
    let closed = w.close();
    created.extend(w.parts.iter().cloned());
    result?;
    closed?;
    Ok(SplitReport {
        parts: std::mem::take(&mut w.parts),
        bytes: len,
    })
}

fn emit<R: Read>(w: &mut Writer, rd: &LineReader<R>, p: &Piece) -> ToolResult<()> {
    w.write(rd.bytes(p))?;
    if p.ends_line {
        w.cur_lines += 1;
    }
    Ok(())
}

fn line_matches(re: &Regex, line: &[u8], enc: Encoding) -> bool {
    let utf8;
    let bytes: &[u8] = if enc == Encoding::Utf8 {
        line
    } else {
        utf8 = decode_to_utf8_vec(enc, line);
        &utf8
    };
    let text = String::from_utf8_lossy(bytes);
    re.is_match(text.trim_end_matches(['\r', '\n']))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-ft-split-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn run_split(input: &Path, mode: SplitMode, tweak: impl Fn(&mut SplitOptions)) -> SplitReport {
        let out = input.parent().unwrap().join("out");
        let mut o = SplitOptions::new(input.to_path_buf(), out, mode);
        tweak(&mut o);
        split_file(&o, &Progress::new()).unwrap()
    }

    fn read_all(r: &SplitReport) -> Vec<Vec<u8>> {
        r.parts.iter().map(|p| fs::read(p).unwrap()).collect()
    }

    #[test]
    fn by_lines_roundtrips() {
        let d = tmp("lines");
        let input = d.join("a.txt");
        let text: String = (0..10).map(|i| format!("line {i}\r\n")).collect();
        fs::write(&input, &text).unwrap();
        let r = run_split(&input, SplitMode::Lines(4), |_| {});
        let parts = read_all(&r);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.concat(), text.as_bytes());
        assert!(r.parts[0].ends_with("a_001.txt"));
        assert_eq!(parts[2], b"line 8\r\nline 9\r\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn by_size_respects_lines_and_bom() {
        let d = tmp("size");
        let input = d.join("b.txt");
        let mut data = vec![0xEF, 0xBB, 0xBF];
        for i in 0..20 {
            data.extend_from_slice(format!("row{i:02}\n").as_bytes());
        }
        fs::write(&input, &data).unwrap();
        let r = run_split(&input, SplitMode::Size(20), |_| {});
        let parts = read_all(&r);
        assert!(parts.len() >= 6);
        assert_eq!(&parts[0][..3], &[0xEF, 0xBB, 0xBF]);
        for p in &parts[1..] {
            assert_ne!(&p[..3], &[0xEF, 0xBB, 0xBF]);
            assert!(p.len() <= 20);
        }
        assert_eq!(parts.concat(), data);
        // BOM in every part.
        let _ = fs::remove_dir_all(d.join("out"));
        let r2 = run_split(&input, SplitMode::Size(20), |o| o.bom_every_part = true);
        for p in read_all(&r2) {
            assert_eq!(&p[..3], &[0xEF, 0xBB, 0xBF]);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn by_size_without_line_respect_keeps_characters_whole() {
        let d = tmp("raw");
        let input = d.join("c.txt");
        let text = "ééééééééééééééééééé"; // 19 x 2 bytes, no newline
        fs::write(&input, text).unwrap();
        let r = run_split(&input, SplitMode::Size(5), |o| o.respect_lines = false);
        let parts = read_all(&r);
        for p in &parts {
            assert!(
                std::str::from_utf8(p).is_ok(),
                "part cut inside a character"
            );
            assert!(p.len() <= 5);
        }
        assert_eq!(parts.concat(), text.as_bytes());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn by_parts_makes_that_many() {
        let d = tmp("parts");
        let input = d.join("d.txt");
        let text: String = (0..100).map(|i| format!("{i:03}\n")).collect();
        fs::write(&input, &text).unwrap();
        let r = run_split(&input, SplitMode::Parts(4), |_| {});
        let parts = read_all(&r);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts.concat(), text.as_bytes());
        assert!(parts.iter().all(|p| p.len() == 100));
        // Raw cuts (no line respect) also give exactly 4 parts.
        let _ = fs::remove_dir_all(d.join("out"));
        let r = run_split(&input, SplitMode::Parts(3), |o| o.respect_lines = false);
        let parts = read_all(&r);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts.concat(), text.as_bytes());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn by_separator() {
        let d = tmp("sep");
        let input = d.join("e.log");
        fs::write(&input, "## A\n1\n2\n## B\n3\n## C\n").unwrap();
        let mode = |place| SplitMode::Separator {
            pattern: "^## ".into(),
            regex: true,
            case_sensitive: true,
            place,
        };
        let r = run_split(&input, mode(SepPlace::StartsPart), |_| {});
        let p = read_all(&r);
        assert_eq!(
            p,
            vec![
                b"## A\n1\n2\n".to_vec(),
                b"## B\n3\n".to_vec(),
                b"## C\n".to_vec()
            ]
        );
        let _ = fs::remove_dir_all(d.join("out"));
        let r = run_split(&input, mode(SepPlace::Discard), |_| {});
        let p = read_all(&r);
        assert_eq!(p, vec![b"1\n2\n".to_vec(), b"3\n".to_vec()]);
        let _ = fs::remove_dir_all(d.join("out"));
        let r = run_split(&input, mode(SepPlace::EndsPart), |_| {});
        let p = read_all(&r);
        assert_eq!(p[0], b"## A\n");
        assert_eq!(p.concat(), b"## A\n1\n2\n## B\n3\n## C\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn utf16_keeps_encoding() {
        let d = tmp("u16");
        let input = d.join("f.txt");
        let mut data = vec![0xFF, 0xFE];
        for l in ["uno\n", "dos\n", "tres\n"] {
            for u in l.encode_utf16() {
                data.extend_from_slice(&u.to_le_bytes());
            }
        }
        fs::write(&input, &data).unwrap();
        let sn = sniff(&input).unwrap();
        assert_eq!(sn.encoding, Encoding::Utf16Le);
        let r = run_split(&input, SplitMode::Lines(1), |o| o.bom_every_part = true);
        let parts = read_all(&r);
        assert_eq!(parts.len(), 3);
        for p in &parts {
            assert_eq!(&p[..2], &[0xFF, 0xFE]);
            assert_eq!(p.len() % 2, 0);
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_existing_and_cleans_up_on_error() {
        let d = tmp("exist");
        let input = d.join("g.txt");
        fs::write(&input, "a\nb\nc\n").unwrap();
        let out = d.join("out");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("g_002.txt"), "x").unwrap();
        let o = SplitOptions::new(input.clone(), out.clone(), SplitMode::Lines(1));
        let e = split_file(&o, &Progress::new()).unwrap_err();
        assert!(e.to_string().contains("Ya existe"));
        assert!(
            !out.join("g_001.txt").exists(),
            "partial parts must be removed"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn cancel_removes_parts() {
        let d = tmp("cancel");
        let input = d.join("h.txt");
        fs::write(&input, "a\nb\n").unwrap();
        let o = SplitOptions::new(input, d.join("out"), SplitMode::Lines(1));
        let p = Progress::new();
        p.cancel();
        assert!(matches!(split_file(&o, &p), Err(ToolError::Cancelled)));
        let _ = fs::remove_dir_all(&d);
    }
}
