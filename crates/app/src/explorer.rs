//! Side bar with the file explorer (a lazily loaded tree of one folder) and
//! "Proyectos" (named sets of folders and files kept in settings.json).
//!
//! Folders are read when they are expanded (at most [`MAX_ENTRIES`]
//! entries each). New / rename / delete ask for the name or a confirmation
//! in a dialog; files open in a tab can be neither renamed nor deleted.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui::{self, Button, Context, RichText, ScrollArea, Sense, TextEdit, Ui};
use serde::{Deserialize, Serialize};

/// Entries read from one folder.
pub const MAX_ENTRIES: usize = 20_000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub name: String,
    /// Folders and files, in the order they were added.
    #[serde(default)]
    pub items: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    name: String,
    path: PathBuf,
    is_dir: bool,
}

#[derive(Default)]
struct Listing {
    entries: Vec<Entry>,
    truncated: bool,
    error: Option<String>,
}

fn read_dir(dir: &Path) -> Listing {
    let mut l = Listing::default();
    match fs::read_dir(dir) {
        Ok(rd) => {
            for e in rd.flatten() {
                if l.entries.len() >= MAX_ENTRIES {
                    l.truncated = true;
                    break;
                }
                let path = e.path();
                let is_dir = e
                    .file_type()
                    .map(|t| t.is_dir() || (t.is_symlink() && path.is_dir()))
                    .unwrap_or(false);
                l.entries.push(Entry {
                    name: e.file_name().to_string_lossy().into_owned(),
                    path,
                    is_dir,
                });
            }
            l.entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
        }
        Err(e) => l.error = Some(e.to_string()),
    }
    l
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// Case-insensitive glob (`*`, `?`) match of the whole name.
pub fn glob_match(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether a file name passes the filter: patterns separated by `;` or
/// `,` (`*.rs;*.toml`); a pattern without wildcards matches as a substring.
pub fn filter_match(filter: &str, name: &str) -> bool {
    let pats: Vec<&str> = filter
        .split([';', ','])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    if pats.is_empty() {
        return true;
    }
    pats.iter().any(|p| {
        if p.contains(['*', '?']) {
            glob_match(p, name)
        } else {
            name.to_lowercase().contains(&p.to_lowercase())
        }
    })
}

/// A file or folder name typed by the user, if valid.
fn valid_name(name: &str) -> Result<&str, &'static str> {
    let n = name.trim();
    if n.is_empty() {
        Err("Escribe un nombre")
    } else if n == "." || n == ".." || n.contains(['/', '\\']) {
        Err("El nombre no puede contener barras ni ser «.» o «..»")
    } else if cfg!(windows) && n.contains([':', '*', '?', '"', '<', '>', '|']) {
        Err("El nombre contiene caracteres no permitidos en Windows")
    } else {
        Ok(n)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dialog {
    NewFile { dir: PathBuf, name: String },
    NewFolder { dir: PathBuf, name: String },
    Rename { path: PathBuf, name: String },
    Delete { path: PathBuf },
    NewProject { name: String },
    RenameProject { index: usize, name: String },
    DeleteProject { index: usize },
}

/// What the side bar asks the application to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerAction {
    Open(PathBuf),
    Message(String),
    /// The projects or the root changed: save them in the settings.
    SettingsChanged,
    /// Add the active document's file to project `i`.
    AddCurrentToProject(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SideTab {
    #[default]
    Archivos,
    Proyectos,
}

#[derive(Default)]
pub struct Explorer {
    pub open: bool,
    pub tab: SideTab,
    pub root: Option<PathBuf>,
    pub projects: Vec<Project>,
    listings: HashMap<PathBuf, Listing>,
    expanded: HashSet<PathBuf>,
    pub filter: String,
    pub show_hidden: bool,
    pub selected: Option<PathBuf>,
    scroll_to: Option<PathBuf>,
    pub dialog: Option<Dialog>,
    dialog_error: Option<String>,
    focus_dialog: bool,
    actions: Vec<ExplorerAction>,
}

impl Explorer {
    pub fn modal_open(&self) -> bool {
        self.dialog.is_some()
    }

    /// Shows `dir` as the tree's root.
    pub fn set_root(&mut self, dir: PathBuf) {
        self.listings.clear();
        self.expanded.clear();
        self.expanded.insert(dir.clone());
        self.root = Some(dir);
        self.selected = None;
        self.tab = SideTab::Archivos;
        self.actions.push(ExplorerAction::SettingsChanged);
    }

    /// Re-reads every loaded folder.
    pub fn refresh(&mut self) {
        self.listings.clear();
    }

    fn listing(&mut self, dir: &Path) -> &Listing {
        if !self.listings.contains_key(dir) {
            let l = read_dir(dir);
            self.listings.insert(dir.to_path_buf(), l);
        }
        &self.listings[dir]
    }

    /// Expands the tree down to `file` (changing the root when the file is
    /// outside it), selects it and scrolls to it.
    pub fn reveal(&mut self, file: &Path) {
        let inside = self.root.as_ref().is_some_and(|r| file.starts_with(r));
        if !inside {
            let Some(parent) = file.parent() else { return };
            self.set_root(parent.to_path_buf());
        }
        let root = self.root.clone().expect("root set");
        let mut dir = file.parent();
        while let Some(d) = dir {
            self.expanded.insert(d.to_path_buf());
            if d == root {
                break;
            }
            dir = d.parent();
        }
        self.listings.retain(|k, _| !file.starts_with(k));
        self.selected = Some(file.to_path_buf());
        self.scroll_to = Some(file.to_path_buf());
        self.open = true;
        self.tab = SideTab::Archivos;
    }

    /// Visible rows: (depth, entry) in tree order.
    fn rows(&mut self) -> Vec<(usize, Entry)> {
        let mut out = Vec::new();
        let Some(root) = self.root.clone() else {
            return out;
        };
        let mut stack: Vec<(usize, Entry)> = Vec::new();
        let push_children =
            |this: &mut Explorer, dir: &Path, depth: usize, stack: &mut Vec<(usize, Entry)>| {
                let filter = this.filter.clone();
                let hidden = this.show_hidden;
                let l = this.listing(dir);
                for e in l.entries.iter().rev() {
                    if !hidden && is_hidden(&e.name) {
                        continue;
                    }
                    if !e.is_dir && !filter_match(&filter, &e.name) {
                        continue;
                    }
                    stack.push((depth, e.clone()));
                }
            };
        push_children(self, &root, 0, &mut stack);
        while let Some((depth, e)) = stack.pop() {
            let expand = e.is_dir && self.expanded.contains(&e.path);
            let path = e.path.clone();
            out.push((depth, e));
            if expand {
                push_children(self, &path, depth + 1, &mut stack);
            }
            if out.len() > 200_000 {
                break;
            }
        }
        out
    }

    /// Draws the side bar (when open) and its dialogs; `open_files` are the
    /// files open in tabs, `current` the active one.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        open_files: &[PathBuf],
        current: Option<&Path>,
    ) -> Vec<ExplorerAction> {
        self.dialog_ui(ctx, open_files);
        if self.open {
            egui::Panel::left("explorer-panel")
                .resizable(true)
                .default_size(260.0)
                .size_range(160.0..=700.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.tab, SideTab::Archivos, "Explorador");
                        ui.selectable_value(&mut self.tab, SideTab::Proyectos, "Proyectos");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("✕").on_hover_text("Cerrar").clicked() {
                                self.open = false;
                            }
                        });
                    });
                    ui.separator();
                    match self.tab {
                        SideTab::Archivos => self.files_ui(ui, current),
                        SideTab::Proyectos => self.projects_ui(ui, current),
                    }
                });
        }
        std::mem::take(&mut self.actions)
    }

    fn files_ui(&mut self, ui: &mut Ui, current: Option<&Path>) {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Abrir carpeta…").clicked() {
                if let Some(d) = rfd::FileDialog::new()
                    .set_title("Carpeta del explorador")
                    .pick_folder()
                {
                    self.set_root(d);
                }
            }
            if ui
                .add_enabled(self.root.is_some(), Button::new("⟳"))
                .on_hover_text("Volver a leer las carpetas")
                .clicked()
            {
                self.refresh();
            }
            if ui
                .add_enabled(current.is_some(), Button::new("◎"))
                .on_hover_text("Mostrar el archivo actual")
                .clicked()
            {
                if let Some(c) = current {
                    self.reveal(c);
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.filter)
                    .hint_text("Filtro: *.rs;*.toml o texto")
                    .desired_width(ui.available_width() - 70.0),
            );
            ui.checkbox(&mut self.show_hidden, "Ocultos");
        });
        let Some(root) = self.root.clone() else {
            ui.add_space(8.0);
            ui.label(RichText::new("Abre una carpeta para ver sus archivos.").weak());
            return;
        };
        ui.label(
            RichText::new(
                root.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.display().to_string()),
            )
            .strong(),
        )
        .on_hover_text(root.display().to_string())
        .context_menu(|ui| self.dir_menu(ui, &root));
        let rows = self.rows();
        if let Some(l) = self.listings.get(&root) {
            if let Some(e) = &l.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        }
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 4.0;
        let mut sa = ScrollArea::both()
            .id_salt("explorer-tree")
            .auto_shrink([false, false]);
        if let Some(target) = self.scroll_to.take() {
            if let Some(i) = rows.iter().position(|(_, e)| e.path == target) {
                let y = (i as f32 * row_h - 3.0 * row_h).max(0.0);
                sa = sa.vertical_scroll_offset(y);
            }
        }
        let mut toggle = None;
        let mut open = None;
        let mut select = None;
        sa.show_rows(ui, row_h, rows.len(), |ui, range| {
            for (depth, e) in &rows[range] {
                ui.horizontal(|ui| {
                    ui.add_space(*depth as f32 * 12.0);
                    let icon = if e.is_dir {
                        if self.expanded.contains(&e.path) {
                            "▾ "
                        } else {
                            "▸ "
                        }
                    } else {
                        "   "
                    };
                    let sel = self.selected.as_ref() == Some(&e.path);
                    let text = format!("{icon}{}", e.name);
                    let r = ui.add(Button::selectable(sel, text).frame_when_inactive(false));
                    if r.clicked() {
                        select = Some(e.path.clone());
                        if e.is_dir {
                            toggle = Some(e.path.clone());
                        }
                    }
                    if r.double_clicked() && !e.is_dir {
                        open = Some(e.path.clone());
                    }
                    r.context_menu(|ui| {
                        if e.is_dir {
                            self.dir_menu(ui, &e.path);
                        } else {
                            self.file_menu(ui, &e.path);
                        }
                    });
                });
            }
        });
        if let Some(p) = toggle {
            if !self.expanded.remove(&p) {
                self.expanded.insert(p);
            }
        }
        if let Some(p) = select {
            self.selected = Some(p);
        }
        if let Some(p) = open {
            self.actions.push(ExplorerAction::Open(p));
        }
        let truncated = self.listings.values().any(|l| l.truncated);
        if truncated {
            ui.label(
                RichText::new(format!(
                    "Algunas carpetas muestran solo {MAX_ENTRIES} entradas."
                ))
                .small()
                .weak(),
            );
        }
    }

    fn dir_menu(&mut self, ui: &mut Ui, dir: &Path) {
        if ui.button("Nuevo archivo…").clicked() {
            self.dialog = Some(Dialog::NewFile {
                dir: dir.to_path_buf(),
                name: String::new(),
            });
            self.focus_dialog = true;
            ui.close();
        }
        if ui.button("Nueva carpeta…").clicked() {
            self.dialog = Some(Dialog::NewFolder {
                dir: dir.to_path_buf(),
                name: String::new(),
            });
            self.focus_dialog = true;
            ui.close();
        }
        if Some(dir) != self.root.as_deref() {
            if ui.button("Usar como carpeta raíz").clicked() {
                self.set_root(dir.to_path_buf());
                ui.close();
            }
            self.common_menu(ui, dir);
        }
        self.project_menu(ui, dir);
    }

    fn file_menu(&mut self, ui: &mut Ui, file: &Path) {
        if ui.button("Abrir").clicked() {
            self.actions.push(ExplorerAction::Open(file.to_path_buf()));
            ui.close();
        }
        self.common_menu(ui, file);
        self.project_menu(ui, file);
    }

    fn common_menu(&mut self, ui: &mut Ui, path: &Path) {
        if ui.button("Renombrar…").clicked() {
            self.dialog = Some(Dialog::Rename {
                path: path.to_path_buf(),
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            });
            self.focus_dialog = true;
            ui.close();
        }
        if ui.button("Eliminar…").clicked() {
            self.dialog = Some(Dialog::Delete {
                path: path.to_path_buf(),
            });
            ui.close();
        }
        if ui.button("Copiar la ruta").clicked() {
            ui.ctx().copy_text(path.display().to_string());
            ui.close();
        }
    }

    fn project_menu(&mut self, ui: &mut Ui, path: &Path) {
        if self.projects.is_empty() {
            return;
        }
        ui.menu_button("Añadir al proyecto", |ui| {
            let mut add = None;
            for (i, p) in self.projects.iter().enumerate() {
                if ui.button(&p.name).clicked() {
                    add = Some(i);
                }
            }
            if let Some(i) = add {
                self.add_to_project(i, path.to_path_buf());
                ui.close();
            }
        });
    }

    /// Adds `path` to project `i` (once).
    pub fn add_to_project(&mut self, i: usize, path: PathBuf) {
        if let Some(p) = self.projects.get_mut(i) {
            if !p.items.contains(&path) {
                p.items.push(path);
                self.actions.push(ExplorerAction::SettingsChanged);
            }
        }
    }

    /// Creates a project (names are unique).
    pub fn create_project(&mut self, name: &str) -> Result<usize, &'static str> {
        let n = name.trim();
        if n.is_empty() {
            return Err("Escribe un nombre");
        }
        if self.projects.iter().any(|p| p.name.eq_ignore_ascii_case(n)) {
            return Err("Ya hay un proyecto con ese nombre");
        }
        self.projects.push(Project {
            name: n.to_string(),
            items: Vec::new(),
        });
        self.actions.push(ExplorerAction::SettingsChanged);
        Ok(self.projects.len() - 1)
    }

    fn projects_ui(&mut self, ui: &mut Ui, current: Option<&Path>) {
        if ui.button("Nuevo proyecto…").clicked() {
            self.dialog = Some(Dialog::NewProject {
                name: String::new(),
            });
            self.focus_dialog = true;
        }
        if self.projects.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Un proyecto agrupa carpetas y archivos con un nombre. Se guardan en la configuración.",
                )
                .weak(),
            );
            return;
        }
        let mut remove_item = None;
        let mut open_all = None;
        let mut pick_folder = None;
        let mut pick_files = None;
        let mut show_dir = None;
        ScrollArea::vertical().id_salt("projects").show(ui, |ui| {
            for (pi, p) in self.projects.iter().enumerate() {
                egui::CollapsingHeader::new(RichText::new(&p.name).strong())
                    .id_salt(("project", pi))
                    .default_open(true)
                    .show(ui, |ui| {
                        for (ii, item) in p.items.iter().enumerate() {
                            ui.horizontal(|ui| {
                                if ui
                                    .small_button("✕")
                                    .on_hover_text("Quitar del proyecto")
                                    .clicked()
                                {
                                    remove_item = Some((pi, ii));
                                }
                                let is_dir = item.is_dir();
                                let name = item
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| item.display().to_string());
                                let label = if is_dir { format!("▸ {name}") } else { name };
                                let r = ui
                                    .add(egui::Label::new(label).sense(Sense::click()))
                                    .on_hover_text(format!(
                                        "{}\n{}",
                                        item.display(),
                                        if is_dir {
                                            "Clic: mostrar en el explorador"
                                        } else {
                                            "Doble clic: abrir"
                                        }
                                    ));
                                if is_dir && r.clicked() {
                                    show_dir = Some(item.clone());
                                } else if !is_dir && r.double_clicked() {
                                    self.actions.push(ExplorerAction::Open(item.clone()));
                                }
                            });
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui.small_button("+ Carpeta…").clicked() {
                                pick_folder = Some(pi);
                            }
                            if ui.small_button("+ Archivos…").clicked() {
                                pick_files = Some(pi);
                            }
                            if ui
                                .add_enabled(
                                    current.is_some(),
                                    Button::new("+ Archivo actual").small(),
                                )
                                .clicked()
                            {
                                self.actions.push(ExplorerAction::AddCurrentToProject(pi));
                            }
                            if ui.small_button("Abrir los archivos").clicked() {
                                open_all = Some(pi);
                            }
                            if ui.small_button("Renombrar…").clicked() {
                                self.dialog = Some(Dialog::RenameProject {
                                    index: pi,
                                    name: p.name.clone(),
                                });
                                self.focus_dialog = true;
                            }
                            if ui.small_button("Eliminar…").clicked() {
                                self.dialog = Some(Dialog::DeleteProject { index: pi });
                            }
                        });
                    });
            }
        });
        if let Some((pi, ii)) = remove_item {
            self.projects[pi].items.remove(ii);
            self.actions.push(ExplorerAction::SettingsChanged);
        }
        if let Some(dir) = show_dir {
            self.set_root(dir);
        }
        if let Some(pi) = pick_folder {
            if let Some(d) = rfd::FileDialog::new()
                .set_title("Añadir carpeta al proyecto")
                .pick_folder()
            {
                self.add_to_project(pi, d);
            }
        }
        if let Some(pi) = pick_files {
            if let Some(files) = rfd::FileDialog::new()
                .set_title("Añadir archivos al proyecto")
                .pick_files()
            {
                for f in files {
                    self.add_to_project(pi, f);
                }
            }
        }
        if let Some(pi) = open_all {
            let files: Vec<PathBuf> = self.projects[pi]
                .items
                .iter()
                .filter(|p| p.is_file())
                .cloned()
                .collect();
            if files.is_empty() {
                self.actions.push(ExplorerAction::Message(
                    "El proyecto no tiene archivos (las carpetas se ven en el explorador)".into(),
                ));
            }
            for f in files {
                self.actions.push(ExplorerAction::Open(f));
            }
        }
    }

    /// Runs the confirmed dialog `d` (also used by the e2e test).
    pub fn apply_dialog(&mut self, d: &Dialog, open_files: &[PathBuf]) -> Result<(), String> {
        let busy = |p: &Path| open_files.iter().any(|o| o.starts_with(p));
        match d {
            Dialog::NewFile { dir, name } | Dialog::NewFolder { dir, name } => {
                let n = valid_name(name)?;
                let target = dir.join(n);
                if target.exists() {
                    return Err(format!("Ya existe «{n}»"));
                }
                if matches!(d, Dialog::NewFile { .. }) {
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)
                        .map_err(|e| format!("No se pudo crear «{n}»: {e}"))?;
                    self.actions.push(ExplorerAction::Open(target.clone()));
                } else {
                    fs::create_dir(&target).map_err(|e| format!("No se pudo crear «{n}»: {e}"))?;
                }
                self.expanded.insert(dir.clone());
                self.listings.remove(dir);
                self.selected = Some(target.clone());
                self.scroll_to = Some(target);
            }
            Dialog::Rename { path, name } => {
                let n = valid_name(name)?;
                if busy(path) {
                    return Err("Cierra antes las pestañas de ese archivo o carpeta".into());
                }
                let target = path.with_file_name(n);
                if target == *path {
                    return Ok(());
                }
                // A case-only rename is allowed (same file on Windows).
                let case_only = target
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&path.to_string_lossy());
                if target.exists() && !case_only {
                    return Err(format!("Ya existe «{n}»"));
                }
                fs::rename(path, &target).map_err(|e| format!("No se pudo renombrar: {e}"))?;
                if let Some(parent) = path.parent() {
                    self.listings.remove(parent);
                }
                if self.expanded.remove(path) {
                    self.expanded.insert(target.clone());
                }
                self.selected = Some(target);
            }
            Dialog::Delete { path } => {
                if busy(path) {
                    return Err("Cierra antes las pestañas de ese archivo o carpeta".into());
                }
                if Some(path) == self.root.as_ref() {
                    return Err("No se puede eliminar la carpeta raíz del explorador".into());
                }
                let r = if path.is_dir() {
                    fs::remove_dir_all(path)
                } else {
                    fs::remove_file(path)
                };
                r.map_err(|e| format!("No se pudo eliminar: {e}"))?;
                if let Some(parent) = path.parent() {
                    self.listings.remove(parent);
                }
                self.expanded.remove(path);
                if self.selected.as_ref() == Some(path) {
                    self.selected = None;
                }
            }
            Dialog::NewProject { name } => {
                self.create_project(name)?;
                self.tab = SideTab::Proyectos;
            }
            Dialog::RenameProject { index, name } => {
                let n = name.trim();
                if n.is_empty() {
                    return Err("Escribe un nombre".into());
                }
                if self
                    .projects
                    .iter()
                    .enumerate()
                    .any(|(i, p)| i != *index && p.name.eq_ignore_ascii_case(n))
                {
                    return Err("Ya hay un proyecto con ese nombre".into());
                }
                if let Some(p) = self.projects.get_mut(*index) {
                    p.name = n.to_string();
                    self.actions.push(ExplorerAction::SettingsChanged);
                }
            }
            Dialog::DeleteProject { index } => {
                if *index < self.projects.len() {
                    self.projects.remove(*index);
                    self.actions.push(ExplorerAction::SettingsChanged);
                }
            }
        }
        Ok(())
    }

    fn dialog_ui(&mut self, ctx: &Context, open_files: &[PathBuf]) {
        let Some(mut d) = self.dialog.clone() else {
            return;
        };
        let mut result: Option<bool> = None;
        let focus = std::mem::take(&mut self.focus_dialog);
        let error = self.dialog_error.clone();
        let r = egui::Modal::new(egui::Id::unique("explorer-dialog")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            let (title, text, name, danger): (&str, String, Option<&mut String>, bool) = match &mut d {
                Dialog::NewFile { dir, name } => (
                    "Nuevo archivo",
                    format!("En {}", dir.display()),
                    Some(name),
                    false,
                ),
                Dialog::NewFolder { dir, name } => (
                    "Nueva carpeta",
                    format!("En {}", dir.display()),
                    Some(name),
                    false,
                ),
                Dialog::Rename { path, name } => {
                    ("Renombrar", format!("{}", path.display()), Some(name), false)
                }
                Dialog::Delete { path } => {
                    let what = if path.is_dir() {
                        format!(
                            "Se eliminará la carpeta «{}» y todo su contenido. No se puede deshacer.",
                            path.display()
                        )
                    } else {
                        format!(
                            "Se eliminará el archivo «{}». No se puede deshacer.",
                            path.display()
                        )
                    };
                    ("Eliminar", what, None, true)
                }
                Dialog::NewProject { name } => (
                    "Nuevo proyecto",
                    "Nombre del proyecto:".to_string(),
                    Some(name),
                    false,
                ),
                Dialog::RenameProject { name, .. } => (
                    "Renombrar proyecto",
                    "Nombre del proyecto:".to_string(),
                    Some(name),
                    false,
                ),
                Dialog::DeleteProject { index } => (
                    "Eliminar proyecto",
                    format!(
                        "Se quitará el proyecto «{}» de la lista (sus archivos no se tocan).",
                        self.projects.get(*index).map_or("", |p| p.name.as_str())
                    ),
                    None,
                    true,
                ),
            };
            ui.heading(title);
            ui.add_space(4.0);
            ui.label(text);
            if let Some(name) = name {
                let te = ui.add(TextEdit::singleline(name).desired_width(400.0));
                if focus {
                    te.request_focus();
                }
                if te.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    result = Some(true);
                }
            }
            if let Some(e) = &error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ok = if danger { "Eliminar" } else { "Aceptar" };
                if ui.button(ok).clicked() {
                    result = Some(true);
                }
                if ui.button("Cancelar").clicked() {
                    result = Some(false);
                }
            });
        });
        if r.should_close() {
            result = Some(false);
        }
        match result {
            Some(true) => match self.apply_dialog(&d, open_files) {
                Ok(()) => {
                    self.dialog = None;
                    self.dialog_error = None;
                }
                Err(e) => {
                    self.dialog = Some(d);
                    self.dialog_error = Some(e);
                }
            },
            Some(false) => {
                self.dialog = None;
                self.dialog_error = None;
            }
            None => self.dialog = Some(d),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_and_filters() {
        assert!(glob_match("*.rs", "main.RS"));
        assert!(glob_match("a?c*", "abcdef"));
        assert!(!glob_match("*.rs", "main.rsx"));
        assert!(glob_match("*", ""));
        assert!(filter_match("", "x"));
        assert!(filter_match("*.rs; *.toml", "Cargo.toml"));
        assert!(filter_match("main", "src_main.c"));
        assert!(!filter_match("*.rs,*.toml", "a.txt"));
    }

    #[test]
    fn names_are_validated() {
        assert!(valid_name("  ").is_err());
        assert!(valid_name("a/b").is_err());
        assert!(valid_name("..").is_err());
        assert_eq!(valid_name(" ok.txt "), Ok("ok.txt"));
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("myedit-explorer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tree_and_file_operations() {
        let d = tmp("ops");
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("sub/x.rs"), "").unwrap();
        fs::write(d.join("b.txt"), "").unwrap();
        fs::write(d.join(".oculto"), "").unwrap();
        let mut e = Explorer::default();
        e.set_root(d.clone());
        let names: Vec<String> = e.rows().iter().map(|r| r.1.name.clone()).collect();
        assert_eq!(names, ["sub", "b.txt"], "folders first, hidden skipped");
        e.reveal(&d.join("sub/x.rs"));
        let rows = e.rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].0, 1);
        assert_eq!(e.selected.as_deref(), Some(d.join("sub/x.rs").as_path()));
        e.filter = "*.txt".into();
        let names: Vec<String> = e.rows().iter().map(|r| r.1.name.clone()).collect();
        assert_eq!(names, ["sub", "b.txt"]);
        e.filter.clear();

        e.apply_dialog(
            &Dialog::NewFile {
                dir: d.clone(),
                name: "nuevo.md".into(),
            },
            &[],
        )
        .unwrap();
        assert!(d.join("nuevo.md").is_file());
        assert!(e
            .apply_dialog(
                &Dialog::NewFile {
                    dir: d.clone(),
                    name: "nuevo.md".into()
                },
                &[]
            )
            .is_err());
        // Open files cannot be renamed or deleted.
        let open = [d.join("nuevo.md")];
        assert!(e
            .apply_dialog(
                &Dialog::Rename {
                    path: d.join("nuevo.md"),
                    name: "otro.md".into()
                },
                &open
            )
            .is_err());
        e.apply_dialog(
            &Dialog::Rename {
                path: d.join("nuevo.md"),
                name: "otro.md".into(),
            },
            &[],
        )
        .unwrap();
        assert!(d.join("otro.md").is_file());
        e.apply_dialog(
            &Dialog::Delete {
                path: d.join("sub"),
            },
            &[],
        )
        .unwrap();
        assert!(!d.join("sub").exists());
        assert!(e
            .apply_dialog(&Dialog::Delete { path: d.clone() }, &[])
            .is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn projects() {
        let mut e = Explorer::default();
        let i = e.create_project("Web").unwrap();
        assert!(e.create_project("web").is_err());
        e.add_to_project(i, PathBuf::from("/a"));
        e.add_to_project(i, PathBuf::from("/a"));
        assert_eq!(e.projects[0].items.len(), 1);
        e.apply_dialog(
            &Dialog::RenameProject {
                index: 0,
                name: "Sitio".into(),
            },
            &[],
        )
        .unwrap();
        assert_eq!(e.projects[0].name, "Sitio");
        let json = serde_json::to_string(&e.projects).unwrap();
        let back: Vec<Project> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e.projects);
        e.apply_dialog(&Dialog::DeleteProject { index: 0 }, &[])
            .unwrap();
        assert!(e.projects.is_empty());
    }
}
