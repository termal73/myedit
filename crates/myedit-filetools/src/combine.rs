//! Combines several files into one, streaming, optionally normalising the
//! encoding and inserting a separator between files.

use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use myedit_core::{Encoding, Transcoder};

use crate::common::{encode_str, msg, newline_bytes, sniff, Progress, ToolResult};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Separator {
    None,
    /// A line break between files.
    Newline,
    /// Custom text (`\n` and `\t` escapes allowed), followed by nothing else.
    Text(String),
}

#[derive(Clone, Debug)]
pub struct CombineOptions {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub separator: Separator,
    /// Add a line break between files only when the previous one does not
    /// end with one (applies to `Separator::None` and `Newline`).
    pub ensure_newline: bool,
    /// Encoding of the result: `None` = that of the first file; files in
    /// another encoding are converted.
    pub target: Option<Encoding>,
    /// Write a BOM at the start (`None` = as the first file).
    pub bom: Option<bool>,
    pub overwrite: bool,
}

impl CombineOptions {
    pub fn new(inputs: Vec<PathBuf>, output: PathBuf) -> Self {
        CombineOptions {
            inputs,
            output,
            separator: Separator::None,
            ensure_newline: true,
            target: None,
            bom: None,
            overwrite: false,
        }
    }
}

#[derive(Debug)]
pub struct CombineReport {
    pub files: usize,
    pub bytes: u64,
    pub encoding: Encoding,
    /// Files that were converted to the target encoding.
    pub converted: usize,
}

pub fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(o) => {
                    out.push('\\');
                    out.push(o);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Tracks the last bytes written, to know whether the output ends in a
/// line break.
struct Tail {
    last: [u8; 2],
    len: usize,
}

impl Tail {
    fn push(&mut self, data: &[u8]) {
        for &b in data.iter().rev().take(2).rev() {
            if self.len == 2 {
                self.last[0] = self.last[1];
                self.last[1] = b;
            } else {
                self.last[self.len] = b;
                self.len += 1;
            }
        }
    }

    fn ends_with_newline(&self, enc: Encoding) -> bool {
        match enc {
            Encoding::Utf16Le => self.len == 2 && self.last == [0x0A, 0x00],
            Encoding::Utf16Be => self.len == 2 && self.last == [0x00, 0x0A],
            _ => self.len > 0 && self.last[self.len - 1] == 0x0A,
        }
    }
}

struct Out<'a> {
    w: BufWriter<File>,
    tail: Tail,
    bytes: u64,
    progress: &'a Progress,
}

impl Out<'_> {
    fn write(&mut self, d: &[u8]) -> ToolResult<()> {
        self.w.write_all(d)?;
        self.tail.push(d);
        self.bytes += d.len() as u64;
        Ok(())
    }
}

fn temp_beside(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    path.with_file_name(format!(
        ".{}.myedit-tmp",
        name.unwrap_or_else(|| "combinado".into())
    ))
}

pub fn combine_files(opts: &CombineOptions, progress: &Progress) -> ToolResult<CombineReport> {
    if opts.inputs.len() < 2 {
        return msg("Añade al menos dos archivos");
    }
    if !opts.overwrite && opts.output.exists() {
        return msg(format!("Ya existe «{}»", opts.output.display()));
    }
    let out_canon = fs::canonicalize(&opts.output).ok();
    let mut total = 0;
    for p in &opts.inputs {
        if out_canon.is_some() && fs::canonicalize(p).ok() == out_canon {
            return msg("El archivo de salida no puede ser uno de los de entrada");
        }
        total += fs::metadata(p)
            .map_err(|e| crate::ToolError::Msg(format!("«{}»: {e}", p.display())))?
            .len();
    }
    progress.set_total(total);
    progress.set_done(0);
    let tmp = temp_beside(&opts.output);
    let res = run(opts, progress, &tmp);
    match res {
        Ok(r) => {
            if let Err(e) = fs::rename(&tmp, &opts.output) {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
            Ok(r)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn run(opts: &CombineOptions, progress: &Progress, tmp: &Path) -> ToolResult<CombineReport> {
    let first = sniff(&opts.inputs[0])?;
    let target = opts.target.unwrap_or(first.encoding);
    let bom = opts.bom.unwrap_or(first.bom);
    let f = crate::create_fresh(tmp)?;
    let mut out = Out {
        w: BufWriter::with_capacity(1 << 20, f),
        tail: Tail {
            last: [0; 2],
            len: 0,
        },
        bytes: 0,
        progress,
    };
    if bom {
        out.write(target.bom())?;
    }
    // Line break style of the first file (CRLF when it uses it).
    let crlf = uses_crlf(&opts.inputs[0], first.encoding);
    let nl = newline_bytes(target, crlf);
    let custom: Option<Vec<u8>> = match &opts.separator {
        Separator::Text(t) => {
            let mut v = Vec::new();
            encode_str(target, &unescape(t), &mut v);
            Some(v)
        }
        _ => None,
    };
    let mut converted = 0;
    let mut buf = vec![0u8; 1 << 20];
    for (i, p) in opts.inputs.iter().enumerate() {
        progress.check()?;
        let sn = sniff(p)?;
        if i > 0 {
            match (&opts.separator, &custom) {
                (Separator::Newline, _) => {
                    if !opts.ensure_newline || !out.tail.ends_with_newline(target) {
                        out.write(&nl)?;
                    }
                }
                (Separator::Text(_), Some(c)) => {
                    if opts.ensure_newline && !out.tail.ends_with_newline(target) {
                        out.write(&nl)?;
                    }
                    out.write(c)?;
                }
                _ => {
                    if opts.ensure_newline && !out.tail.ends_with_newline(target) {
                        out.write(&nl)?;
                    }
                }
            }
        }
        let mut f = File::open(p)?;
        f.seek(SeekFrom::Start(sn.bom_len as u64))?;
        out.progress.add_done(sn.bom_len as u64);
        if sn.encoding == target {
            loop {
                progress.check()?;
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                out.write(&buf[..n])?;
                progress.add_done(n as u64);
            }
        } else {
            converted += 1;
            let mut tr = Transcoder::new(sn.encoding);
            let mut utf8 = Vec::new();
            let mut enc_buf = Vec::new();
            loop {
                progress.check()?;
                let n = f.read(&mut buf)?;
                utf8.clear();
                tr.feed(&buf[..n], n == 0, &mut utf8)?;
                // The transcoder emits whole characters.
                let s = String::from_utf8_lossy(&utf8);
                enc_buf.clear();
                encode_str(target, &s, &mut enc_buf);
                out.write(&enc_buf)?;
                progress.add_done(n as u64);
                if n == 0 {
                    break;
                }
            }
        }
    }
    out.w.flush()?;
    out.w.get_ref().sync_all()?;
    Ok(CombineReport {
        files: opts.inputs.len(),
        bytes: out.bytes,
        encoding: target,
        converted,
    })
}

fn uses_crlf(path: &Path, enc: Encoding) -> bool {
    let mut head = Vec::new();
    if let Ok(f) = File::open(path) {
        let _ = f.take(256 << 10).read_to_end(&mut head);
    }
    let text = crate::common::decode_to_utf8_vec(enc, &head);
    text.windows(2).any(|w| w == b"\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-ft-comb-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn concatenates_with_newline_when_missing() {
        let d = tmp("basic");
        fs::write(d.join("a.txt"), "uno\n").unwrap();
        fs::write(d.join("b.txt"), "dos").unwrap();
        fs::write(d.join("c.txt"), "tres\n").unwrap();
        let o = CombineOptions::new(
            vec![d.join("a.txt"), d.join("b.txt"), d.join("c.txt")],
            d.join("all.txt"),
        );
        let r = combine_files(&o, &Progress::new()).unwrap();
        assert_eq!(r.files, 3);
        assert_eq!(
            fs::read_to_string(d.join("all.txt")).unwrap(),
            "uno\ndos\ntres\n"
        );
        assert!(!temp_beside(&d.join("all.txt")).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn custom_separator_and_bom_handling() {
        let d = tmp("sep");
        fs::write(d.join("a.txt"), b"\xEF\xBB\xBFuno\n").unwrap();
        fs::write(d.join("b.txt"), b"\xEF\xBB\xBFdos\n").unwrap();
        let mut o = CombineOptions::new(vec![d.join("a.txt"), d.join("b.txt")], d.join("o.txt"));
        o.separator = Separator::Text("---\\n".into());
        combine_files(&o, &Progress::new()).unwrap();
        assert_eq!(
            fs::read(d.join("o.txt")).unwrap(),
            b"\xEF\xBB\xBFuno\n---\ndos\n"
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn normalises_encodings() {
        let d = tmp("enc");
        // UTF-16LE with BOM: "é\n"
        fs::write(d.join("a.txt"), [0xFF, 0xFE, 0xE9, 0x00, 0x0A, 0x00]).unwrap();
        // UTF-16BE with BOM: "ñ"
        fs::write(d.join("b.txt"), [0xFE, 0xFF, 0x00, 0xF1]).unwrap();
        let mut o = CombineOptions::new(vec![d.join("a.txt"), d.join("b.txt")], d.join("o.txt"));
        o.target = Some(Encoding::Utf8);
        o.bom = Some(false);
        let r = combine_files(&o, &Progress::new()).unwrap();
        assert_eq!(r.converted, 2);
        assert_eq!(fs::read_to_string(d.join("o.txt")).unwrap(), "é\nñ");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_output_equal_to_input() {
        let d = tmp("same");
        fs::write(d.join("a.txt"), "a").unwrap();
        fs::write(d.join("b.txt"), "b").unwrap();
        let mut o = CombineOptions::new(vec![d.join("a.txt"), d.join("b.txt")], d.join("a.txt"));
        o.overwrite = true;
        assert!(combine_files(&o, &Progress::new()).is_err());
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "a");
        let _ = fs::remove_dir_all(&d);
    }
}
