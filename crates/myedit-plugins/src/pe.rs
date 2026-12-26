//! Pre-load checks of a plug-in DLL read from disk (never mapped or run):
//! a 64-bit x64 DLL exporting the plug-in entry points. Lets the plug-in
//! manager explain why a file is skipped before `LoadLibrary` runs any of
//! its code.

use std::fs;
use std::io;
use std::path::Path;

/// The seven exports fixed by the SDK's `exports.def`.
pub const EXPORTS: [&str; 7] = [
    "OnCommand",
    "QueryStatus",
    "OnEvents",
    "GetMenuTextID",
    "GetStatusMessageID",
    "GetBitmapID",
    "PlugInProc",
];

/// Exports without which the host cannot drive a plug-in at all.
pub const REQUIRED: [&str; 3] = ["OnCommand", "OnEvents", "PlugInProc"];

const MACHINE_AMD64: u16 = 0x8664;
const MACHINE_I386: u16 = 0x14c;
const MACHINE_ARM64: u16 = 0xaa64;
const FILE_DLL: u16 = 0x2000;

#[derive(Debug, PartialEq, Eq)]
pub enum PeError {
    NotPe,
    Machine(u16),
    NotDll,
    MissingExports(Vec<&'static str>),
}

impl std::fmt::Display for PeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PeError::NotPe => write!(f, "no es una biblioteca de Windows válida (PE)"),
            PeError::Machine(MACHINE_I386) => {
                write!(
                    f,
                    "es un plug-in de 32 bits (x86); My Edit solo carga plug-ins x64"
                )
            }
            PeError::Machine(MACHINE_ARM64) => {
                write!(f, "es un plug-in ARM64; My Edit solo carga plug-ins x64")
            }
            PeError::Machine(m) => {
                write!(f, "arquitectura no compatible (0x{m:04x}); se necesita x64")
            }
            PeError::NotDll => write!(f, "no es un DLL"),
            PeError::MissingExports(m) => write!(
                f,
                "no es un plug-in compatible: faltan las funciones {}",
                m.join(", ")
            ),
        }
    }
}

/// What the checks found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PeInfo {
    pub exports: Vec<String>,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

struct Section {
    va: u32,
    size: u32,
    raw: u32,
}

fn rva_to_off(sections: &[Section], rva: u32) -> Option<usize> {
    sections
        .iter()
        .find(|s| rva >= s.va && rva < s.va + s.size.max(1))
        .map(|s| (rva - s.va + s.raw) as usize)
}

fn cstr_at(b: &[u8], o: usize) -> Option<String> {
    let tail = b.get(o..)?;
    let end = tail.iter().position(|&c| c == 0)?;
    Some(String::from_utf8_lossy(&tail[..end]).into_owned())
}

/// Checks the bytes of a DLL.
pub fn check(b: &[u8]) -> Result<PeInfo, PeError> {
    if b.get(0..2) != Some(b"MZ") {
        return Err(PeError::NotPe);
    }
    let pe = u32_at(b, 0x3c).ok_or(PeError::NotPe)? as usize;
    if b.get(pe..pe + 4) != Some(b"PE\0\0") {
        return Err(PeError::NotPe);
    }
    let coff = pe + 4;
    let machine = u16_at(b, coff).ok_or(PeError::NotPe)?;
    if machine != MACHINE_AMD64 {
        return Err(PeError::Machine(machine));
    }
    let nsect = u16_at(b, coff + 2).ok_or(PeError::NotPe)? as usize;
    let opt_size = u16_at(b, coff + 16).ok_or(PeError::NotPe)? as usize;
    let chars = u16_at(b, coff + 18).ok_or(PeError::NotPe)?;
    if chars & FILE_DLL == 0 {
        return Err(PeError::NotDll);
    }
    let opt = coff + 20;
    if u16_at(b, opt) != Some(0x20b) {
        return Err(PeError::NotPe); // not PE32+
    }
    // PE32+: data directories start at +112; export is entry 0.
    let export_rva = u32_at(b, opt + 112).ok_or(PeError::NotPe)?;
    let sect0 = opt + opt_size;
    let sections: Vec<Section> = (0..nsect)
        .filter_map(|i| {
            let s = sect0 + i * 40;
            Some(Section {
                va: u32_at(b, s + 12)?,
                size: u32_at(b, s + 8)?.max(u32_at(b, s + 16)?),
                raw: u32_at(b, s + 20)?,
            })
        })
        .collect();
    let mut exports = Vec::new();
    if export_rva != 0 {
        if let Some(ed) = rva_to_off(&sections, export_rva) {
            let n = u32_at(b, ed + 24).unwrap_or(0) as usize;
            let names = u32_at(b, ed + 32).and_then(|r| rva_to_off(&sections, r));
            if let Some(names) = names {
                for i in 0..n.min(65536) {
                    let Some(name) = u32_at(b, names + i * 4)
                        .and_then(|r| rva_to_off(&sections, r))
                        .and_then(|o| cstr_at(b, o))
                    else {
                        break;
                    };
                    exports.push(name);
                }
            }
        }
    }
    let missing: Vec<&'static str> = REQUIRED
        .iter()
        .copied()
        .filter(|r| !exports.iter().any(|e| e == r))
        .collect();
    if !missing.is_empty() {
        return Err(PeError::MissingExports(missing));
    }
    Ok(PeInfo { exports })
}

/// Reads and checks a DLL file.
pub fn check_file(path: &Path) -> io::Result<Result<PeInfo, PeError>> {
    Ok(check(&fs::read(path)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_pe_and_wrong_machine() {
        assert_eq!(check(b"hello"), Err(PeError::NotPe));
        let mut b = vec![0u8; 512];
        b[0..2].copy_from_slice(b"MZ");
        b[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        b[0x80..0x84].copy_from_slice(b"PE\0\0");
        b[0x84..0x86].copy_from_slice(&MACHINE_I386.to_le_bytes());
        assert_eq!(check(&b), Err(PeError::Machine(MACHINE_I386)));
        assert!(PeError::Machine(MACHINE_I386)
            .to_string()
            .contains("32 bits"));
        b[0x84..0x86].copy_from_slice(&MACHINE_AMD64.to_le_bytes());
        assert_eq!(check(&b), Err(PeError::NotDll));
    }

    #[cfg(windows)]
    #[test]
    fn own_system_dll_is_not_a_plugin() {
        let sys = std::env::var_os("SystemRoot").map(std::path::PathBuf::from);
        if let Some(p) = sys.map(|s| s.join("System32").join("kernel32.dll")) {
            match check_file(&p).unwrap() {
                Err(PeError::MissingExports(m)) => assert_eq!(m.len(), 3),
                other => panic!("{other:?}"),
            }
        }
    }
}
