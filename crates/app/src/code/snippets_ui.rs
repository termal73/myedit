//! "Fragmentos" window: list, add, edit, delete and insert snippets. User
//! snippets are stored as VS Code-compatible JSON in
//! `%APPDATA%\MyEdit\snippets` (Linux: `~/.config/myedit/snippets`); the
//! built-in ones are read-only (they can be duplicated to edit).

use std::path::PathBuf;

use eframe::egui::{self, Context, RichText, TextEdit};
use myedit_lsp::snippet_file::{self, Entry, Origin, SnippetDef};

/// Folder of the user's snippet files.
pub fn snippets_dir() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join("snippets"))
}

#[derive(Default)]
pub struct Library {
    pub entries: Vec<Entry>,
    pub errors: Vec<String>,
    loaded: bool,
}

impl Library {
    pub fn ensure_loaded(&mut self) {
        if !self.loaded {
            self.reload();
        }
    }

    pub fn reload(&mut self) {
        let dir = snippets_dir();
        let (e, errs) = snippet_file::load_all(dir.as_deref());
        self.entries = e;
        self.errors = errs;
        self.loaded = true;
    }

    /// Snippets for a language; user ones shadow built-ins with the same
    /// name.
    pub fn for_language(&mut self, lang: Option<&str>) -> Vec<&SnippetDef> {
        self.ensure_loaded();
        let mut out: Vec<&SnippetDef> = Vec::new();
        for e in self.entries.iter().rev() {
            if e.def.applies_to(lang) && !out.iter().any(|d| d.name == e.def.name) {
                out.push(&e.def);
            }
        }
        out.reverse();
        out
    }

    /// The snippet whose prefix is exactly `word`.
    pub fn by_prefix(&mut self, lang: Option<&str>, word: &str) -> Option<SnippetDef> {
        if word.is_empty() {
            return None;
        }
        self.for_language(lang)
            .into_iter()
            .find(|d| d.prefixes.iter().any(|p| p == word))
            .cloned()
    }
}

/// The edit form.
struct Form {
    /// Being edited: (file, old name); `None` for a new snippet.
    old: Option<(PathBuf, String)>,
    name: String,
    prefixes: String,
    languages: String,
    description: String,
    body: String,
}

impl Form {
    fn from_def(d: &SnippetDef, old: Option<(PathBuf, String)>) -> Form {
        Form {
            old,
            name: d.name.clone(),
            prefixes: d.prefixes.join(", "),
            languages: d.languages.join(", "),
            description: d.description.clone(),
            body: d.body.clone(),
        }
    }

    fn to_def(&self) -> Result<SnippetDef, &'static str> {
        let split = |s: &str| -> Vec<String> {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        };
        let d = SnippetDef {
            name: self.name.trim().to_string(),
            prefixes: split(&self.prefixes),
            body: self.body.replace("\r\n", "\n"),
            description: self.description.trim().to_string(),
            languages: split(&self.languages)
                .into_iter()
                .map(|l| l.to_lowercase())
                .collect(),
        };
        if d.name.is_empty() {
            return Err("Falta el nombre");
        }
        if d.prefixes.is_empty() {
            return Err("Falta al menos un prefijo");
        }
        if d.body.is_empty() {
            return Err("El cuerpo está vacío");
        }
        Ok(d)
    }
}

pub struct SnippetsWindow {
    pub open: bool,
    filter: String,
    only_lang: bool,
    sel: Option<usize>,
    form: Option<Form>,
    status: Option<String>,
}

impl Default for SnippetsWindow {
    fn default() -> Self {
        SnippetsWindow {
            open: false,
            filter: String::new(),
            only_lang: true,
            sel: None,
            form: None,
            status: None,
        }
    }
}

pub enum SnippetAction {
    Insert(SnippetDef),
}

impl SnippetsWindow {
    pub fn show(
        &mut self,
        ctx: &Context,
        lib: &mut Library,
        lang: Option<&str>,
    ) -> Option<SnippetAction> {
        if !self.open {
            return None;
        }
        lib.ensure_loaded();
        let mut action = None;
        let mut open = self.open;
        egui::Window::new(crate::i18n::tr("Fragmentos"))
            .open(&mut open)
            .default_size([720.0, 460.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Filtrar:");
                    ui.add(TextEdit::singleline(&mut self.filter).desired_width(180.0));
                    ui.checkbox(
                        &mut self.only_lang,
                        format!("Solo de {}", lang.unwrap_or("texto (globales)")),
                    );
                    if ui.button("Recargar").clicked() {
                        lib.reload();
                        self.sel = None;
                    }
                    if let Some(dir) = snippets_dir() {
                        ui.label(RichText::new(dir.display().to_string()).small().weak())
                            .on_hover_text("Carpeta de tus fragmentos (formato JSON de VS Code)");
                    }
                });
                for e in &lib.errors {
                    ui.colored_label(egui::Color32::from_rgb(200, 60, 60), e);
                }
                ui.separator();
                let rows: Vec<usize> = lib
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| !self.only_lang || e.def.applies_to(lang))
                    .filter(|(_, e)| {
                        let f = self.filter.trim().to_lowercase();
                        f.is_empty()
                            || e.def.name.to_lowercase().contains(&f)
                            || e.def.prefixes.iter().any(|p| p.to_lowercase().contains(&f))
                    })
                    .map(|(i, _)| i)
                    .collect();
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(260.0);
                        egui::ScrollArea::vertical()
                            .id_salt("snip-list")
                            .max_height(360.0)
                            .show(ui, |ui| {
                                for &i in &rows {
                                    let e = &lib.entries[i];
                                    let origin = match e.origin {
                                        Origin::BuiltIn => " (integrado)",
                                        Origin::User(_) => "",
                                    };
                                    let t = format!("{}  —  {}{origin}", e.def.first_prefix(), e.def.name);
                                    if ui.selectable_label(self.sel == Some(i), t).clicked() {
                                        self.sel = Some(i);
                                        self.form = None;
                                    }
                                }
                            });
                        ui.horizontal(|ui| {
                            if ui.button("Nuevo").clicked() {
                                let def = SnippetDef {
                                    name: String::new(),
                                    prefixes: Vec::new(),
                                    body: "$0".into(),
                                    description: String::new(),
                                    languages: lang.map(|l| vec![l.to_string()]).unwrap_or_default(),
                                };
                                self.form = Some(Form::from_def(&def, None));
                            }
                        });
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        if let Some(f) = &mut self.form {
                            egui::Grid::new("snip-form").num_columns(2).show(ui, |ui| {
                                ui.label("Nombre");
                                ui.text_edit_singleline(&mut f.name);
                                ui.end_row();
                                ui.label("Prefijos");
                                ui.text_edit_singleline(&mut f.prefixes)
                                    .on_hover_text("Separados por comas");
                                ui.end_row();
                                ui.label("Lenguajes");
                                ui.text_edit_singleline(&mut f.languages).on_hover_text(
                                    "Identificadores LSP separados por comas (rust, python…); vacío = todos",
                                );
                                ui.end_row();
                                ui.label("Descripción");
                                ui.text_edit_singleline(&mut f.description);
                                ui.end_row();
                            });
                            ui.label("Cuerpo ($1, ${2:texto}, $0, $TM_FILENAME, $CURRENT_YEAR…):");
                            ui.add(
                                TextEdit::multiline(&mut f.body)
                                    .code_editor()
                                    .desired_rows(10)
                                    .desired_width(f32::INFINITY),
                            );
                            let (save, cancel) = ui
                                .horizontal(|ui| (ui.button("Guardar").clicked(), ui.button("Cancelar").clicked()))
                                .inner;
                            if save {
                                match (f.to_def(), snippets_dir()) {
                                    (Ok(d), Some(dir)) => {
                                        let old = f.old.clone();
                                        let r = snippet_file::save_user(
                                            &dir,
                                            &d,
                                            old.as_ref().map(|(p, n)| (p.as_path(), n.as_str())),
                                        );
                                        self.status = Some(match r {
                                            Ok(p) => format!("Guardado en {}", p.display()),
                                            Err(e) => format!("No se pudo guardar: {e}"),
                                        });
                                        lib.reload();
                                        self.sel = lib.entries.iter().position(|e| {
                                            e.def.name == d.name && e.origin != Origin::BuiltIn
                                        });
                                        self.form = None;
                                    }
                                    (Err(e), _) => self.status = Some(e.to_string()),
                                    (_, None) => {
                                        self.status = Some("No hay carpeta de configuración".into())
                                    }
                                }
                            } else if cancel {
                                self.form = None;
                            }
                        } else if let Some(e) = self.sel.and_then(|i| lib.entries.get(i)).cloned() {
                            ui.label(RichText::new(&e.def.name).strong());
                            ui.label(format!("Prefijos: {}", e.def.prefixes.join(", ")));
                            ui.label(format!(
                                "Lenguajes: {}",
                                if e.def.languages.is_empty() {
                                    "todos".to_string()
                                } else {
                                    e.def.languages.join(", ")
                                }
                            ));
                            if !e.def.description.is_empty() {
                                ui.label(&e.def.description);
                            }
                            egui::ScrollArea::vertical()
                                .id_salt("snip-body")
                                .max_height(220.0)
                                .show(ui, |ui| {
                                    ui.label(RichText::new(&e.def.body).monospace());
                                });
                            ui.horizontal(|ui| {
                                if ui.button("Insertar").clicked() {
                                    action = Some(SnippetAction::Insert(e.def.clone()));
                                }
                                match &e.origin {
                                    Origin::User(p) => {
                                        if ui.button("Editar").clicked() {
                                            self.form = Some(Form::from_def(
                                                &e.def,
                                                Some((p.clone(), e.def.name.clone())),
                                            ));
                                        }
                                        if ui.button("Eliminar").clicked() {
                                            self.status = Some(match snippet_file::remove_user(p, &e.def.name) {
                                                Ok(()) => format!("«{}» eliminado", e.def.name),
                                                Err(err) => format!("No se pudo eliminar: {err}"),
                                            });
                                            lib.reload();
                                            self.sel = None;
                                        }
                                    }
                                    Origin::BuiltIn => {
                                        if ui
                                            .button("Duplicar para editar")
                                            .on_hover_text("Los fragmentos integrados no se modifican")
                                            .clicked()
                                        {
                                            let mut d = e.def.clone();
                                            d.name = format!("{} (mío)", d.name);
                                            self.form = Some(Form::from_def(&d, None));
                                        }
                                    }
                                }
                            });
                        } else {
                            ui.label(
                                RichText::new(
                                    "Elige un fragmento o crea uno nuevo. Escribe su prefijo y pulsa Tab (o Ctrl+Espacio) para insertarlo.",
                                )
                                .weak(),
                            );
                        }
                        if let Some(s) = &self.status {
                            ui.separator();
                            ui.label(RichText::new(s).small());
                        }
                    });
                });
            });
        self.open = open;
        if action.is_some() {
            self.open = false;
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_languages_and_prefixes() {
        let mut lib = Library::default();
        let (e, errs) = snippet_file::load_all(None);
        assert!(errs.is_empty());
        lib.entries = e;
        lib.loaded = true;
        assert!(lib.by_prefix(Some("rust"), "fn").is_some());
        assert!(lib.by_prefix(Some("python"), "fn").is_none());
        assert!(lib.by_prefix(Some("python"), "fecha").is_some(), "global");
        assert!(
            lib.by_prefix(Some("typescript"), "flecha").is_some(),
            "javascript"
        );
        assert!(lib.by_prefix(None, "").is_none());
    }

    #[test]
    fn form_validation() {
        let mut f = Form::from_def(
            &SnippetDef {
                name: " a ".into(),
                prefixes: vec![],
                body: "x".into(),
                description: String::new(),
                languages: vec![],
            },
            None,
        );
        assert!(f.to_def().is_err());
        f.prefixes = "p1, p2 ,".into();
        f.languages = "Rust".into();
        let d = f.to_def().unwrap();
        assert_eq!(d.prefixes, ["p1", "p2"]);
        assert_eq!(d.languages, ["rust"]);
        assert_eq!(d.name, "a");
    }
}
