//! Saving over another user's file (a group-writable file in a shared
//! folder) would make it ours: refused with an explanation. Its own test
//! binary because it switches the effective user of the whole process.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use myedit_core::Document;

mod common;

#[test]
fn saving_over_another_users_file_is_refused() {
    // SAFETY: plain libc calls.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("needs root to create a file of another user: skipped");
        return;
    }
    let dir = common::TempDir::new("owner");
    fs::set_permissions(&*dir, fs::Permissions::from_mode(0o777)).unwrap();
    let p = dir.join("shared.txt");
    fs::write(&p, "theirs\n").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o666)).unwrap();
    // Act as "nobody" (65534): the file belongs to root.
    assert_eq!(unsafe { libc::setegid(65534) }, 0);
    assert_eq!(unsafe { libc::seteuid(65534) }, 0);
    {
        let mut d = Document::open(&p).unwrap();
        d.insert(0, "mine ").unwrap();
        let err = d.save_blocking().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("pertenece a otro usuario (root)"), "{msg}");
        assert!(d.is_dirty() && d.can_undo());
        // "Save as" a new file of our own works.
        let q = dir.join("copy.txt");
        d.save_as(&q, Default::default()).unwrap();
        while d.is_saving() {
            d.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(fs::read_to_string(&q).unwrap(), "mine theirs\n");
        assert_eq!(fs::metadata(&q).unwrap().uid(), 65534);
        assert_eq!(fs::read_to_string(&p).unwrap(), "theirs\n");
        // The refusal offers writing in place, which keeps the owner.
        let mut d = Document::open(&p).unwrap();
        d.insert(0, "edited ").unwrap();
        let err = d.save_blocking().unwrap_err();
        assert!(matches!(
            myedit_core::SaveConflict::of(&err),
            Some(myedit_core::SaveConflict::NeedsInPlace(_))
        ));
        d.save_blocking_with(myedit_core::SaveOptions {
            method: myedit_core::SaveMethod::InPlace,
            ..Default::default()
        })
        .unwrap();
    }
    assert_eq!(unsafe { libc::seteuid(0) }, 0);
    assert_eq!(unsafe { libc::setegid(0) }, 0);
    assert_eq!(fs::read_to_string(&p).unwrap(), "edited theirs\n");
    assert_eq!(fs::metadata(&p).unwrap().uid(), 0, "still theirs");
    assert_eq!(fs::metadata(&p).unwrap().mode() & 0o777, 0o666, "mode kept");
}
