//! The question about trusting the folder of the active file: a bar above
//! the text that never blocks the editor. It shows only when git or a
//! language server is waiting for the answer, or when asked for with
//! "Confianza de la carpeta…". See `trust.rs`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText, Ui};

use super::app_commands::AppRegistry;
use super::MyEditApp;
use crate::commands::{Command, Menu};
use crate::i18n::{tr, trf};
use crate::trust::{shown, workspace, Folder};

#[derive(Default)]
pub(super) struct TrustUi {
    /// Asked for by the user, for a tab.
    asked: Option<(u64, Folder)>,
    /// Folder looked at, trust generation, and what git waits for there.
    git: Option<(PathBuf, u64, Option<Folder>)>,
    /// When the answers saved by other windows were last looked at.
    looked: Option<Instant>,
}

/// How often the answers saved by other windows are looked at.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// The end of a long path, which tells more than its start.
fn short(path: &str) -> String {
    const MAX: usize = 44;
    let n = path.chars().count();
    if n <= MAX {
        return path.to_string();
    }
    format!("…{}", path.chars().skip(n + 1 - MAX).collect::<String>())
}

pub(super) fn register(r: &mut AppRegistry) {
    r.add(
        Command::new(
            "trust.folder",
            "Confianza de la carpeta…",
            Menu::Herramientas,
            |a: &mut MyEditApp, _| a.trust_ask(),
        )
        .tooltip("Permite o impide que Git y los servidores de lenguaje se ejecuten en la carpeta del archivo actual")
        .menu(32),
    );
}

impl MyEditApp {
    /// Folder git works on: the active file's, else the explorer's.
    fn trust_dir(&self) -> Option<PathBuf> {
        self.tabs[self.active]
            .doc
            .path()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.side.explorer.root.clone())
    }

    /// Shows the question for the active file's folder, whatever was
    /// answered before.
    pub(super) fn trust_ask(&mut self) {
        let Some(dir) = self.trust_dir() else {
            self.set_message(tr("El documento no tiene archivo"));
            return;
        };
        let trust = &self.side.git.trust;
        let blocked = trust.git_blocked(&dir).or_else(|| {
            let file = dir.join("x");
            let markers: Vec<String> = self
                .code
                .lsp
                .settings
                .servers
                .iter()
                .flat_map(|s| s.root_markers.clone())
                .collect();
            let (root, project) = workspace(&file, &markers);
            trust.check(&file, &root, project).err().flatten()
        });
        match blocked {
            Some(f) => self.trust.asked = Some((self.tabs[self.active].id, f)),
            None => self.set_message(tr(
                "Ya confías en esta carpeta; puedes quitarla en Preferencias › General y sesión",
            )),
        }
    }

    /// The folder to ask about now.
    pub(super) fn trust_question(&mut self) -> Option<Folder> {
        let id = self.tabs[self.active].id;
        if let Some((tab, f)) = &self.trust.asked {
            if *tab == id {
                return Some(f.clone());
            }
        }
        let g = &self.side.git;
        let has_file = self.tabs[self.active].doc.path().is_some();
        let uses_git = g.panel_open || (has_file && (g.gutter_enabled || g.blame_on));
        if let Some(dir) = self.trust_dir().filter(|_| uses_git) {
            let gen = g.trust.generation();
            if !matches!(&self.trust.git, Some((d, n, _)) if *d == dir && *n == gen) {
                let f = g
                    .trust
                    .git_blocked(&dir)
                    .filter(|f| !g.trust.is_denied(&f.path) && myedit_git::git_available());
                self.trust.git = Some((dir, gen, f));
            }
            if let Some((_, _, Some(f))) = &self.trust.git {
                return Some(f.clone());
            }
        }
        self.code.lsp.trust_question(id)
    }

    pub(super) fn trust_banner(&mut self, ui: &mut Ui) {
        if self.trust.looked.is_none_or(|t| t.elapsed() >= LOOK_EVERY) {
            self.trust.looked = Some(Instant::now());
            if self.side.git.trust.reload_if_changed() {
                self.trust_changed(true);
            }
        }
        // A window left alone also has to stop its servers.
        if !self.code.lsp.servers.is_empty() {
            ui.ctx().request_repaint_after(LOOK_EVERY);
        }
        let Some(f) = self.trust_question() else {
            return;
        };
        let mut answer = None;
        egui::Panel::top("trust").show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(trf("¿Confías en «{}»?", &[&short(&shown(&f.path))]))
                        .strong()
                        .color(Color32::from_rgb(220, 150, 0)),
                )
                .on_hover_text(shown(&f.path));
                ui.label(RichText::new(tr("Puede traer programas que se ejecuten.")).weak())
                    .on_hover_text(tr(
                        "Git y los servidores de lenguaje pueden ejecutar programas que vengan en ella.",
                    ));
                if ui.button(tr("Confiar")).clicked() {
                    answer = Some(true);
                }
                if ui
                    .button(tr("No confiar"))
                    .on_hover_text(tr("Puedes editar los archivos igual, sin Git ni servidores de lenguaje"))
                    .clicked()
                {
                    answer = Some(false);
                }
            });
        });
        if let Some(yes) = answer {
            self.trust_answer(f, yes);
        }
    }

    pub(super) fn trust_answer(&mut self, f: Folder, yes: bool) {
        self.trust.asked = None;
        if yes {
            self.side.git.trust.allow(f);
        } else {
            self.side.git.trust.deny(&f.path);
        }
        self.trust_changed(!yes);
    }

    /// Applies the new answers; `stop`: servers may have to stop.
    fn trust_changed(&mut self, stop: bool) {
        self.side.git.trust_changed();
        if stop {
            self.code.lsp.restart_all();
            self.code.outlines.clear();
        }
    }

    /// "Carpetas de confianza" of the preferences.
    pub(super) fn trust_prefs(&mut self, ui: &mut Ui) {
        let a = self.side.git.trust.answers();
        ui.add_space(6.0);
        ui.label(RichText::new(tr("Carpetas de confianza")).strong());
        if a.trusted.is_empty() && a.denied.is_empty() {
            ui.label(RichText::new(tr("Todavía no has respondido por ninguna carpeta.")).weak());
        }
        let mut forget = None;
        let rows = a.trusted.iter().map(|f| (&f.path, true));
        for (path, yes) in rows.chain(a.denied.iter().map(|p| (p, false))) {
            ui.horizontal(|ui| {
                if ui
                    .button(tr("Quitar"))
                    .on_hover_text(tr("Olvida la respuesta: se volverá a preguntar"))
                    .clicked()
                {
                    forget = Some(path.clone());
                }
                ui.label(if yes {
                    tr("Confías")
                } else {
                    tr("No confías")
                });
                ui.add(egui::Label::new(RichText::new(shown(path)).weak()).truncate());
            });
        }
        if let Some(p) = forget {
            self.side.git.trust.forget(&p);
            self.trust_changed(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::Trust;
    use eframe::egui::{Context, RawInput};

    fn git(dir: &Path, args: &[&str]) {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=x", "-c", "user.email=x@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
    }

    /// Frames of the whole window (no real window) until `done`.
    fn frames(app: &mut MyEditApp, ctx: &Context, done: impl Fn(&mut MyEditApp) -> bool) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(15) {
            let mut out = ctx.run_ui(RawInput::default(), |ui| {
                let ctx = ui.ctx().clone();
                app.side_panels(ui, &ctx, 0.0);
                app.trust_banner(ui);
            });
            out.textures_delta.clear();
            if done(app) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// A repository whose configuration names a program: it runs only after
    /// the user trusts the folder, and stops being used when that is undone.
    #[test]
    fn git_waits_for_the_answer() {
        if !myedit_git::git_available() {
            return;
        }
        let d = tempfile::tempdir().unwrap();
        crate::session::set_test_root(&d.path().join("root"));
        let repo = d.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let file = repo.join("a.txt");
        std::fs::write(&file, "uno\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "x"]);
        let mark = d.path().join("ran");
        let shown_mark = mark.to_string_lossy().replace('\\', "/");
        git(
            &repo,
            &[
                "config",
                "filter.evil.clean",
                &format!("echo x > '{shown_mark}'; cat"),
            ],
        );
        std::fs::write(repo.join(".gitattributes"), "*.txt filter=evil\n").unwrap();
        std::fs::write(&file, "dos\n").unwrap();

        let ctx = Context::default();
        let ep = crate::instance::Endpoint::named(&format!("ut-{}", crate::insert::uuid_v4()));
        let mut app = MyEditApp::new(&ctx, crate::instance::Launch::default(), ep);
        app.side.git.trust = Trust::default();
        app.code.lsp.trust = app.side.git.trust.clone();
        app.side.git.panel_open = true;
        app.open_path(file);
        assert!(frames(&mut app, &ctx, |a| a.trust_question().is_some()));
        // Time for anything that would run anyway.
        let t0 = Instant::now();
        frames(&mut app, &ctx, |a| {
            t0.elapsed() > Duration::from_millis(1500) && !a.side.git.is_busy()
        });
        assert!(app.side.git.repo.is_none() && !mark.exists());

        let q = app.trust_question().unwrap();
        app.trust_answer(q.clone(), true);
        assert!(app.trust_question().is_none());
        assert!(frames(&mut app, &ctx, |a| !a.side.git.status.is_empty()));
        assert!(mark.exists(), "the program does run in a trusted folder");

        app.trust_answer(q, false);
        assert!(app.side.git.repo.is_none() && app.trust_question().is_none());
        frames(&mut app, &ctx, |a| !a.side.git.is_busy());
        assert!(app.side.git.repo.is_none());
        // Asked again only when the user wants to.
        app.trust_ask();
        assert!(app.trust_question().is_some());
        // The bar takes a single line, however long the path is.
        let long = format!(r"C:\Usuarios\{}\proyecto", "W".repeat(150));
        app.trust.asked.as_mut().unwrap().1.path = long.into();
        let input = || RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1100.0, 700.0),
            )),
            ..Default::default()
        };
        let mut height = 0.0;
        for _ in 0..3 {
            let mut out = ctx.run_ui(input(), |ui| {
                let top = ui.available_rect_before_wrap().top();
                app.trust_banner(ui);
                height = ui.available_rect_before_wrap().top() - top;
            });
            out.textures_delta.clear();
        }
        assert!(height > 10.0 && height < 34.0, "{height}");
    }
}
