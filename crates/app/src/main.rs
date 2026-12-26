//! My Edit: a text editor for huge files (Windows and Linux).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agent_tools;
mod agent_ui;
mod ai_ui;
mod app;
mod bookmark_store;
mod bookmarks;
mod changes;
mod charcheck;
mod clip_history;
mod code;
mod commands;
mod compare_view;
mod csvgrid;
mod display;
mod editor;
mod explorer;
mod filetypes;
mod find;
mod folding;
mod format;
mod fuzzy;
mod git_ui;
mod grep_ui;
mod hexview;
mod highlight;
mod i18n;
mod icon;
mod insert;
mod instance;
mod json_panel;
mod keybindings;
mod linefilter;
mod lineview;
mod links;
mod macros;
mod markup;
mod markup_check;
mod palette;
mod panel_settings;
#[cfg(not(windows))]
mod paths;
mod print;
mod print_sys;
mod projection;
mod regex_ui;
mod results;
mod scroll;
mod session;
mod settings;
mod settings_guard;
mod soft_window;
mod stats;
mod sync;
mod tags;
mod tail;
mod text;
mod theme_colors;
mod transforms_ui;
mod trust;
mod uicfg;
mod updates;
mod web;
#[cfg(windows)]
mod win_frame;
mod win_shell;
mod winhelp;
mod wordmarks;
mod ws_settings;

use std::io::Write;

use eframe::egui;

/// With the "windows" subsystem the process has no console: attach to the
/// parent's one so `--version`/`--help` print in cmd/PowerShell. Redirected
/// output (pipes, files) already has valid handles and is left alone.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    // SAFETY: plain Win32 calls without pointers; failure is harmless.
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h as isize == -1 {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn attach_console() {}

fn print_and_exit(text: &str) -> ! {
    attach_console();
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
    std::process::exit(0)
}

/// Limits the DLL search of the whole process to System32 and folders added with `AddDllDirectory` (the plug-in host adds
/// the plug-in and EmEditor folders): no DLL planting through the current
/// directory or PATH.
#[cfg(windows)]
fn harden_dll_search() {
    use windows_sys::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32, LOAD_LIBRARY_SEARCH_USER_DIRS,
    };
    // SAFETY: plain Win32 call without pointers; failure keeps the default.
    unsafe {
        SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32 | LOAD_LIBRARY_SEARCH_USER_DIRS);
    }
}

#[cfg(not(windows))]
fn harden_dll_search() {}

/// `--mcp-stdio`: relays MCP JSON-RPC between stdin/stdout and the HTTP
/// server of the running instance (port from settings.json, token from the
/// key store). Errors go to stderr; the token is never printed.
fn mcp_stdio() -> ! {
    attach_console();
    let settings = settings::Settings::load();
    let port = settings
        .extra
        .get("mcp_port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(myedit_ai::mcp::DEFAULT_PORT);
    let token = settings::config_dir()
        .and_then(|d| myedit_ai::keystore::load_secret(&d, "mcp_token"))
        .unwrap_or_default();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let stdin = std::io::stdin();
    let code = match myedit_ai::mcp::stdio_bridge(&url, &token, stdin.lock(), std::io::stdout()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("myedit --mcp-stdio: {e}");
            1
        }
    };
    std::process::exit(code)
}

/// Fonts of the system for characters ours lack, listed when first needed.
fn add_system_fonts(ctx: &egui::Context) {
    let system = std::sync::OnceLock::new();
    ctx.add_font_provider(std::sync::Arc::new(move |r: &egui::FallbackRequest<'_>| {
        use egui::FontProvider as _;
        system
            .get_or_init(egui_system_font_provider::SystemFontProvider::new)
            .font_for(r)
    }));
}

/// The app in an eframe window (OpenGL).
struct OnGpu {
    app: Box<dyn app::Window>,
    hwnd: Option<isize>,
}

impl eframe::App for OnGpu {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.app.raw_input(ctx, raw);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.app.frame(ui, self.hwnd);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.app.exit();
    }
}

#[cfg(windows)]
fn native_handle(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn native_handle(_: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

fn main() -> eframe::Result {
    harden_dll_search();
    let exists = |p: &std::path::Path| p.exists();
    let mut launch = match instance::parse_args(std::env::args_os().skip(1), &exists) {
        instance::Cli::Version => print_and_exit(&format!("My Edit {}", app::VERSION)),
        instance::Cli::Help => print_and_exit(instance::HELP),
        instance::Cli::McpStdio => mcp_stdio(),
        instance::Cli::Open(l) => l,
    };
    instance::absolutize(&mut launch);
    // Single instance: hand the files to the running window and exit.
    let settings = settings::Settings::load();
    let endpoint = instance::Endpoint::for_config(settings::config_dir().as_deref());
    if settings.workspace.single_instance
        && !launch.new_window
        && instance::forward(&endpoint, &launch).is_ok()
    {
        return Ok(());
    }

    // Temp files left behind by an instance that crashed or was killed
    // (spilled transform output, transcoded originals). Off the UI thread.
    let _ = std::thread::Builder::new()
        .name("myedit-temp-cleanup".into())
        .spawn(|| {
            // Except the staged copies of interrupted in-place saves that
            // recovery files refer to (restored by the session).
            let keep = session::session_dir()
                .map(|d| session::referenced_staged_files(&d))
                .unwrap_or_default();
            myedit_core::remove_stale_temp_files_except(&keep);
        });

    let size = 64;
    let icon = egui::IconData {
        rgba: icon::render(size),
        width: size,
        height: size,
    };
    // Where and how the window was last time (if still on a monitor).
    let place = settings.window.placement(&win_shell::point_visible);
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("My Edit")
        .with_app_id("MyEdit")
        .with_inner_size(place.size)
        .with_min_inner_size(winhelp::MIN_WINDOW)
        .with_maximized(place.maximized)
        .with_drag_and_drop(true)
        // The title bar is drawn by the app (titlebar.rs); on Windows the
        // frame stays and only the caption goes (win_frame.rs).
        .with_decorations(!app::UNDECORATED)
        .with_icon(icon);
    if let Some(p) = place.pos {
        viewport = viewport.with_position(p);
    }
    // Test runs open on the second monitor (win_shell.rs); the size stays
    // the one each test asks for.
    if let Some(p) = win_shell::test_window_position() {
        viewport = viewport.with_position(p);
    }
    if soft_window::wanted(settings.graphics_card) {
        let start = Box::new(move |ctx: &egui::Context, hwnd| {
            add_system_fonts(ctx);
            app::create(ctx, hwnd, launch, endpoint)
        });
        return soft_window::run(viewport, start).map_err(|e| {
            // A release has no console.
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("My Edit")
                .set_description(format!("No se pudo abrir la ventana: {e}"))
                .show();
            eframe::Error::AppCreation(e.into())
        });
    }
    let options = eframe::NativeOptions {
        viewport,
        // Ours (below) lists the system fonts only when a text needs them:
        // listing them takes time and memory at every start.
        system_font_fallback: false,
        ..Default::default()
    };
    eframe::run_native(
        "My Edit",
        options,
        Box::new(move |cc| {
            add_system_fonts(&cc.egui_ctx);
            let hwnd = native_handle(cc);
            Ok(Box::new(OnGpu {
                app: app::create(&cc.egui_ctx, hwnd, launch, endpoint),
                hwnd,
            }))
        }),
    )
}
