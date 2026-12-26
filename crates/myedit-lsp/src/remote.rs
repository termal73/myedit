//! Paths that reach another computer or a device. On Windows merely asking
//! whether `\\server\share\x` exists sends the user's credentials (NTLM) to
//! that server, so paths that come from the text of a document are checked
//! here before anything touches the disk.

use std::path::{Component, Path};

/// Whether `p` names a network share or a device (`\\server\share`,
/// `\\?\UNC\…`, `\\.\…`). Purely lexical; always `false` outside Windows.
pub fn is_remote(p: &Path) -> bool {
    use std::path::Prefix::{Disk, VerbatimDisk};
    // The system's own prefix, which `Path` does not know.
    if cfg!(windows) && p.as_os_str().as_encoded_bytes().starts_with(br"\??\") {
        return true;
    }
    matches!(p.components().next(), Some(Component::Prefix(x))
        if !matches!(x.kind(), Disk(_) | VerbatimDisk(_)))
}

/// Whether `p` is remote and is not under the same share as `base` (a
/// project that lives on a share may refer to its own files).
pub fn leaves_share(p: &Path, base: &Path) -> bool {
    is_remote(p) && p.components().next() != base.components().next()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn shares_and_devices_are_remote() {
        for p in [
            r"\\evil.com\s\a.c",
            "//evil.com/s/a.c",
            r"\\?\UNC\evil.com\s\a",
            r"\\.\pipe\x",
            r"\\?\GLOBALROOT\x",
            r"\??\UNC\evil.com\s\a",
        ] {
            assert!(is_remote(Path::new(p)), "{p}");
        }
        for p in [r"C:\a\b.c", r"\\?\C:\a", r"a\b.c", r"\a", ""] {
            assert!(!is_remote(Path::new(p)), "{p}");
        }
        let base = Path::new(r"\\nas\code\proj");
        assert!(!leaves_share(Path::new(r"\\nas\code\lib\a.c"), base));
        assert!(leaves_share(Path::new(r"\\evil\code\a.c"), base));
        assert!(leaves_share(Path::new(r"\\evil\s\a.c"), Path::new(r"C:\p")));
    }
}
