//! Saving keeps private files private, and backups never follow links.

use myedit_core::{Document, SaveOptions};

fn dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("myedit-sec-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn edit_and_save(p: &std::path::Path, o: SaveOptions) {
    let mut doc = Document::open(p).unwrap();
    while !matches!(doc.load_state(), myedit_core::LoadState::Ready) {
        doc.poll();
    }
    doc.insert(0, "x").unwrap();
    doc.save_as_blocking(p, o).unwrap();
}

#[cfg(windows)]
#[test]
fn saving_keeps_the_access_list_and_the_download_mark() {
    use std::process::Command;
    let d = dir("acl");
    let p = d.join("secreto.txt");
    std::fs::write(&p, "hola").unwrap();
    let zone = format!("{}:Zone.Identifier", p.display());
    std::fs::write(&zone, "[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
    let sys = std::env::var("SystemRoot").unwrap() + r"\System32\icacls.exe";
    let user = std::env::var("USERNAME").unwrap();
    let ok = Command::new(&sys)
        .arg(&p)
        .args(["/inheritance:r", "/grant:r", &format!("{user}:F")])
        .output()
        .unwrap();
    assert!(ok.status.success());
    let list = || {
        let o = Command::new(&sys).arg(&p).output().unwrap().stdout;
        String::from_utf8_lossy(&o).into_owned()
    };
    let before = list();
    edit_and_save(&p, SaveOptions::default());
    assert_eq!(std::fs::read(&p).unwrap(), b"xhola");
    assert_eq!(list(), before);
    assert!(std::fs::read_to_string(&zone).unwrap().contains("ZoneId=3"));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_backup_replaces_the_old_one() {
    let d = dir("bak");
    let (p, b) = (d.join("a.txt"), d.join("a.txt.bak"));
    std::fs::write(&p, "uno").unwrap();
    std::fs::write(&b, "viejo").unwrap();
    #[cfg(unix)]
    let victim = {
        let v = d.join("victima");
        std::fs::write(&v, "intacta").unwrap();
        std::fs::remove_file(&b).unwrap();
        std::os::unix::fs::symlink(&v, &b).unwrap();
        v
    };
    edit_and_save(
        &p,
        SaveOptions {
            backup: Some(b.clone()),
            ..Default::default()
        },
    );
    assert_eq!(std::fs::read(&b).unwrap(), b"uno");
    #[cfg(unix)]
    assert_eq!(std::fs::read(&victim).unwrap(), b"intacta");
    assert_eq!(
        std::fs::read_dir(&d).unwrap().count(),
        2 + usize::from(cfg!(unix))
    );
    let _ = std::fs::remove_dir_all(&d);
}
