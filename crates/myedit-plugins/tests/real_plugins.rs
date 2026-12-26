//! Local-only smoke test against the user's installed EmEditor plug-ins
//! (never in CI: the DLLs are not redistributable and are not part of the
//! repository). Runs only when `MYEDIT_EE_PLUGINS_DIR` names the folder
//! (or `MYEDIT_EE_PLUGINS_DIR=auto` for the default installation); skips
//! cleanly otherwise. Windows stay invisible: the frame is never shown.
//!
//! ```text
//! set MYEDIT_EE_PLUGINS_DIR=auto
//! cargo test -p myedit-plugins --test real_plugins -- --nocapture
//! ```

#![cfg(windows)]

mod common;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use common::{create_frame, pump, Access, Fake};
use myedit_core::Document;
use myedit_plugins::*;

fn folder() -> Option<PathBuf> {
    let v = std::env::var("MYEDIT_EE_PLUGINS_DIR").ok()?;
    let p = if v == "auto" {
        config::default_plugin_folder()?
    } else {
        PathBuf::from(v)
    };
    p.is_dir().then_some(p)
}

/// A watchdog: a plug-in showing a modal box in a headless run would hang.
fn watchdog(secs: u64) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(secs));
        eprintln!("real_plugins: tiempo agotado ({secs} s); ¿un plug-in abrió un cuadro modal?");
        std::process::exit(3);
    });
}

#[test]
fn installed_plugins_load_and_supported_ones_run() {
    let Some(folder) = folder() else {
        eprintln!("real_plugins: omitido (MYEDIT_EE_PLUGINS_DIR no definido o carpeta ausente)");
        return;
    };
    watchdog(120);
    let dir = std::env::temp_dir().join(format!("myedit-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let only = std::env::var("MYEDIT_EE_PLUGINS_ONLY").ok();
    let mut config = PluginConfig {
        import_emeditor_settings: false,
        ..Default::default()
    };
    for p in config::discover(&folder).unwrap() {
        let f = p.file_name().unwrap().to_string_lossy().into_owned();
        let on = match &only {
            Some(list) => list
                .split(',')
                .any(|x| f.to_ascii_lowercase().starts_with(&x.to_ascii_lowercase())),
            None => true,
        };
        config.set_enabled(&f, on);
    }
    let frame = create_frame();
    let fake = Rc::new(RefCell::new(Fake::new()));
    {
        let mut f = fake.borrow_mut();
        let a = dir.join("primero.txt");
        let b = dir.join("segundo.txt");
        std::fs::write(&a, "uno dos tres\ncuatro cinco\nseis\n").unwrap();
        std::fs::write(&b, "hola dos\n").unwrap();
        f.docs[0].doc = Document::open(&a).unwrap();
        f.docs[1].doc = Document::open(&b).unwrap();
        while !f.docs.iter().all(|d| d.doc.line_count().complete) {
            for d in &mut f.docs {
                d.doc.poll();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let len = f.docs[0].doc.byte_len();
        f.docs[0].anchor = 0;
        f.docs[0].caret = len;
    }
    install(
        frame as isize,
        Rc::new(Access(fake.clone())),
        HostOptions {
            config,
            emeditor_root: config::emeditor_root_for(&folder),
            folder: Some(folder.clone()),
            data_dir: dir.clone(),
            lcid: 3082,
            extra: Vec::new(),
        },
    )
    .unwrap();
    pump(500);
    notify(fake.borrow().state());
    pump(300);

    println!("\n== Plug-ins de {} ==", folder.display());
    for p in plugins() {
        println!(
            "{:<20} {:?} nombre={:?} menú={:?} ayuda={:?} icono={:?} props={} [{}]",
            p.file,
            p.state,
            p.name,
            p.menu_text,
            p.tooltip,
            p.icon.as_ref().map(|i| (i.width, i.height)),
            p.has_properties,
            p.note
        );
        let stem = p.path.file_stem().unwrap_or_default().to_string_lossy();
        let supported = config::SUPPORTED
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&stem));
        if supported && !matches!(p.state, PluginState::Disabled) {
            assert_eq!(p.state, PluginState::Active, "{}", p.file);
            assert!(!p.menu_text.is_empty(), "{}", p.file);
        }
    }
    for n in take_notices() {
        println!("aviso: {}", n.text());
    }

    for name in ["WordCount", "Search", "OpenDocuments"] {
        let Some(p) = plugins()
            .into_iter()
            .find(|p| p.file.eq_ignore_ascii_case(&format!("{name}.dll")))
        else {
            continue;
        };
        if p.state != PluginState::Active {
            continue;
        }
        println!("\n== {name}: OnCommand ==");
        let before: Vec<u32> = bars().iter().map(|b| b.id).collect();
        run_command(p.index);
        pump(1500);
        let new: Vec<BarInfo> = bars()
            .into_iter()
            .filter(|b| !before.contains(&b.id))
            .collect();
        for b in &new {
            set_bar_rect(
                b.id,
                Some(PxRect {
                    left: 0,
                    top: 0,
                    right: 360,
                    bottom: 400,
                }),
            );
        }
        pump(1500);
        for (id, _, client) in bar_windows() {
            if new.iter().any(|b| b.id == id) {
                println!(
                    "barra {id} ({:?}):",
                    new.iter().find(|b| b.id == id).map(|b| &b.title)
                );
                for l in describe_window(client) {
                    println!("  {l}");
                }
            }
        }
        assert!(
            !new.is_empty() || plugins()[p.index].checked,
            "{name} no abrió su barra"
        );
        let Some((_, _, client)) = bar_windows()
            .into_iter()
            .find(|(id, _, _)| new.iter().any(|b| b.id == *id))
        else {
            continue;
        };
        if name == "Search" {
            // Type a query into its own edit box and press its button
            // (messages to our own process's controls, no input injection).
            let edit = find_control(client, "Edit", "");
            let button = find_control(client, "Button", "buscar");
            let w: Vec<u16> = "dos\0".encode_utf16().collect();
            // SAFETY: controls of our own process.
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    SendMessageW, SetWindowTextW, BM_CLICK,
                };
                SetWindowTextW(edit as _, w.as_ptr());
                SendMessageW(button as _, BM_CLICK, 0, 0);
            }
            pump(1500);
            println!("tras buscar «dos»:");
            for l in describe_window(client) {
                println!("  {l}");
            }
            let f = fake.borrow();
            println!(
                "selección doc activo: {:?}",
                (f.active, f.docs[f.active].anchor, f.docs[f.active].caret)
            );
        }
        if name == "OpenDocuments" {
            fake.borrow_mut().active = 1;
            notify(fake.borrow().state());
            pump(800);
            println!("tras cambiar de documento:");
            for l in describe_window(client) {
                println!("  {l}");
            }
        }
    }
    println!("\n== Mensajes no implementados ==");
    for (p, m, n) in coverage() {
        println!("{p}: {m} ×{n}");
    }
    println!("busy: {}", busy_hits());
    for n in take_notices() {
        println!("aviso: {}", n.text());
    }
    shutdown();
    // SAFETY: our own window.
    unsafe { windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(frame) };
    pump(50);
    let _ = std::fs::remove_dir_all(&dir);
}
