//! User keyboard shortcuts: `keybindings.json` next to `settings.json`
//! (`%APPDATA%\MyEdit`, Linux `$XDG_CONFIG_HOME/myedit`).
//!
//! The file is a JSON object from command id to its shortcuts, replacing
//! the defaults of that command:
//!
//! ```json
//! {
//!   "edit.duplicate_line": ["Ctrl+D"],
//!   "search.goto_line": "Ctrl+L",
//!   "file.close_tab": []
//! }
//! ```
//!
//! A string is one shortcut, `[]` or `null` removes them all. Two-stroke
//! shortcuts are written `"Ctrl+K, Ctrl+C"` (the first chord, then the
//! second); a prefix that is also a shortcut of its own is not used for
//! sequences (reported as a warning), so a sequence never hides a key. Parsing is
//! lenient: bad entries, unknown commands (e.g. from a newer version) and
//! conflicts are reported as warnings (status bar + "Atajos de teclado"
//! dialog), never block startup, and unknown entries are kept on save.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;

use eframe::egui::Key;
use serde_json::{Map, Value};

use crate::commands::{is_symbol_key, parse_seq, seq_label, seq_string, Chord, Seq};

pub const FILE_NAME: &str = "keybindings.json";

pub fn path() -> Option<PathBuf> {
    crate::settings::config_dir().map(|d| d.join(FILE_NAME))
}

/// Shortcuts the system turns into clipboard events (egui-winit): they
/// never reach the shortcut dispatcher as keys, so they can only belong to
/// the clipboard command itself.
pub fn reserved_owner(c: &Chord) -> Option<&'static str> {
    let ctrl_only = c.ctrl && !c.alt && !c.shift;
    match c.key {
        Key::C if ctrl_only => Some("edit.copy"),
        Key::X if ctrl_only => Some("edit.cut"),
        Key::V if ctrl_only => Some("edit.paste"),
        Key::Insert if cfg!(windows) && c.ctrl && !c.alt && !c.shift => Some("edit.copy"),
        Key::Insert if cfg!(windows) && c.shift && !c.alt && !c.ctrl => Some("edit.paste"),
        Key::Delete if cfg!(windows) && c.shift && !c.alt && !c.ctrl => Some("edit.cut"),
        _ => None,
    }
}

/// The user's overrides as read from / written to the file.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    /// The file contents (unknown and invalid entries included), written
    /// back on save so nothing the user typed is lost.
    raw: Map<String, Value>,
    /// Valid entries: command id -> shortcuts.
    parsed: BTreeMap<String, Vec<Chord>>,
    /// Two-stroke shortcuts of the same entries.
    parsed_seqs: BTreeMap<String, Vec<Seq>>,
    /// Problems found while parsing.
    pub warnings: Vec<String>,
    /// The file existed but was not a JSON object: back it up before the
    /// first save instead of overwriting it.
    unreadable: bool,
}

impl Overrides {
    pub fn parse(text: &str) -> Overrides {
        match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(raw)) => Overrides::from_map(raw),
            Ok(_) => Overrides {
                warnings: vec![format!(
                    "{FILE_NAME} no es un objeto JSON; se usan los atajos predeterminados"
                )],
                unreadable: true,
                ..Default::default()
            },
            Err(e) => Overrides {
                warnings: vec![format!(
                    "{FILE_NAME} no es JSON válido ({e}); se usan los atajos predeterminados"
                )],
                unreadable: true,
                ..Default::default()
            },
        }
    }

    fn from_map(raw: Map<String, Value>) -> Overrides {
        let mut o = Overrides {
            raw,
            ..Default::default()
        };
        o.reparse();
        o
    }

    fn reparse(&mut self) {
        self.parsed.clear();
        self.parsed_seqs.clear();
        self.warnings.clear();
        for (id, v) in &self.raw {
            let items: Vec<&Value> = match v {
                Value::Null => Vec::new(),
                Value::String(_) => vec![v],
                Value::Array(a) => a.iter().collect(),
                _ => {
                    self.warnings.push(format!(
                        "«{id}»: se esperaba un atajo o una lista de atajos; se ignora"
                    ));
                    continue;
                }
            };
            let mut chords = Vec::new();
            let mut seqs = Vec::new();
            for it in items {
                match it.as_str().map(parse_seq) {
                    Some(Ok(Some(q))) => {
                        if !seqs.contains(&q) {
                            seqs.push(q)
                        }
                    }
                    Some(Ok(None)) => {
                        if let Ok(c) = Chord::parse(it.as_str().unwrap_or_default()) {
                            if !chords.contains(&c) {
                                chords.push(c)
                            }
                        }
                    }
                    Some(Err(e)) => self.warnings.push(format!(
                        "«{id}»: atajo «{}» no válido: {e}",
                        it.as_str().unwrap_or("")
                    )),
                    None => self
                        .warnings
                        .push(format!("«{id}»: {it} no es un atajo; se ignora")),
                }
            }
            self.parsed.insert(id.clone(), chords);
            self.parsed_seqs.insert(id.clone(), seqs);
        }
    }

    /// Reads the file; a missing file means no overrides.
    pub fn load() -> Overrides {
        match path().map(fs::read_to_string) {
            Some(Ok(text)) => Overrides::parse(&text),
            _ => Overrides::default(),
        }
    }

    /// Writes the file atomically.
    pub fn save(&mut self) -> Result<(), String> {
        let p = path().ok_or("No se encuentra la carpeta de configuración")?;
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        if self.unreadable && p.exists() {
            let _ = fs::rename(&p, p.with_extension("json.bak"));
            self.unreadable = false;
        }
        let json = self.to_json();
        let tmp = p.with_extension("json.tmp");
        fs::write(&tmp, json).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &p).map_err(|e| e.to_string())
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(&Value::Object(self.raw.clone())).unwrap_or_default()
    }

    /// The user's shortcuts for `id`, if they replace the defaults.
    pub fn get(&self, id: &str) -> Option<&[Chord]> {
        self.parsed.get(id).map(Vec::as_slice)
    }

    /// The user's two-stroke shortcuts for `id`, if the entry replaces the
    /// defaults.
    pub fn get_seqs(&self, id: &str) -> Option<&[Seq]> {
        self.parsed_seqs.get(id).map(Vec::as_slice)
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.parsed.keys().map(String::as_str)
    }

    /// Replaces the shortcuts of `id` (no two-stroke ones).
    #[cfg(test)]
    pub fn set(&mut self, id: &str, chords: &[Chord]) {
        self.set_all(id, chords, &[]);
    }

    /// Replaces the shortcuts and two-stroke shortcuts of `id`.
    pub fn set_all(&mut self, id: &str, chords: &[Chord], seqs: &[Seq]) {
        let v = Value::Array(
            chords
                .iter()
                .map(|c| Value::String(c.to_string()))
                .chain(seqs.iter().map(|q| Value::String(seq_string(q))))
                .collect(),
        );
        self.raw.insert(id.to_string(), v);
        self.reparse();
    }

    /// Back to the default shortcuts of `id`.
    pub fn reset(&mut self, id: &str) {
        self.raw.remove(id);
        self.reparse();
    }

    pub fn reset_all(&mut self) {
        self.raw.clear();
        self.reparse();
    }
}

/// What the resolver needs to know about a command.
pub struct CommandKeys<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub defaults: &'a [Chord],
    pub seqs: &'a [Seq],
}

/// Effective shortcuts after applying the overrides.
#[derive(Debug, Default)]
pub struct Keymap {
    /// Per command (registry order).
    pub chords: Vec<Vec<Chord>>,
    /// Command index of each shortcut.
    lookup: HashMap<Chord, usize>,
    /// Two-stroke shortcuts per command (registry order).
    pub seqs: Vec<Vec<Seq>>,
    /// Command index of each two-stroke shortcut.
    seq_lookup: HashMap<Seq, usize>,
    /// Command indexes whose shortcuts come from the user file.
    pub user: Vec<bool>,
    /// Parse problems, unknown commands and conflicts (non-blocking).
    pub warnings: Vec<String>,
}

impl Keymap {
    /// Applies `ov` to the defaults. A shortcut set by the user takes it
    /// away from a command that has it by default; the same shortcut set
    /// twice by the user (or twice by default) is a conflict: the first
    /// command keeps it and a warning is reported, as is a user shortcut
    /// `Ctrl+Alt+<key>` that types a character with AltGr on the current
    /// keyboard layout (Windows reports AltGr as Ctrl+Alt).
    pub fn resolve(cmds: &[CommandKeys], ov: &Overrides) -> Keymap {
        Keymap::resolve_with(cmds, ov, &altgr_char)
    }

    /// [`resolve`](Keymap::resolve) with `altgr` telling the character
    /// AltGr plus a chord's key types, if any (tests use a fixed layout).
    pub fn resolve_with(
        cmds: &[CommandKeys],
        ov: &Overrides,
        altgr: &dyn Fn(&Chord) -> Option<char>,
    ) -> Keymap {
        let mut km = Keymap {
            chords: vec![Vec::new(); cmds.len()],
            seqs: vec![Vec::new(); cmds.len()],
            user: vec![false; cmds.len()],
            warnings: ov.warnings.clone(),
            ..Default::default()
        };
        for id in ov.ids() {
            if !cmds.iter().any(|c| c.id == id) {
                km.warnings.push(format!(
                    "«{id}»: comando desconocido (se conserva en {FILE_NAME})"
                ));
            }
        }
        // Users first, so their shortcuts win over the defaults.
        for pass_user in [true, false] {
            for (i, c) in cmds.iter().enumerate() {
                let (list, user) = match ov.get(c.id) {
                    Some(l) => (l, true),
                    None => (c.defaults, false),
                };
                if user != pass_user {
                    continue;
                }
                km.user[i] = user;
                for &ch in list {
                    if let Some(owner) = reserved_owner(&ch).filter(|o| *o != c.id) {
                        km.warnings.push(format!(
                            "{}: reservado para el portapapeles ({owner}); no se puede usar en «{}»",
                            ch.label(),
                            c.name
                        ));
                        continue;
                    }
                    match km.lookup.get(&ch) {
                        None => {
                            km.lookup.insert(ch, i);
                            km.chords[i].push(ch);
                            if let Some(t) =
                                (user && ch.ctrl && ch.alt).then(|| altgr(&ch)).flatten()
                            {
                                km.warnings.push(format!(
                                    "{} («{}») es AltGr en esta distribución de teclado y escribe «{t}»: el atajo puede impedir escribirlo",
                                    ch.label(),
                                    c.name
                                ));
                            }
                        }
                        Some(&j) if km.user[j] && !user => {
                            // Default taken over by a user binding: intended.
                        }
                        Some(&j) => km.warnings.push(format!(
                            "{} está asignado a «{}» y a «{}»; se usa en «{}»",
                            ch.label(),
                            cmds[j].name,
                            c.name,
                            cmds[j].name
                        )),
                    }
                }
            }
        }
        // Two-stroke shortcuts, once every single shortcut is known: a
        // prefix that is a shortcut of its own keeps working as that one.
        let mut seq_user = vec![false; cmds.len()];
        for pass_user in [true, false] {
            for (i, c) in cmds.iter().enumerate() {
                let (list, user) = match ov.get_seqs(c.id) {
                    Some(l) => (l, true),
                    None => (c.seqs, false),
                };
                if user != pass_user {
                    continue;
                }
                seq_user[i] = user;
                for &q in list {
                    if let Some(j) = km.lookup.get(&q[0]).copied() {
                        km.warnings.push(format!(
                            "{}: {} es el atajo de «{}»; no se puede usar como primera pulsación en «{}»",
                            seq_label(&q),
                            q[0].label(),
                            cmds[j].name,
                            c.name
                        ));
                        continue;
                    }
                    match km.seq_lookup.get(&q) {
                        None => {
                            km.seq_lookup.insert(q, i);
                            km.seqs[i].push(q);
                        }
                        Some(&j) if seq_user[j] && !user => {}
                        Some(&j) => km.warnings.push(format!(
                            "{} está asignado a «{}» y a «{}»; se usa en «{}»",
                            seq_label(&q),
                            cmds[j].name,
                            c.name,
                            cmds[j].name
                        )),
                    }
                }
            }
        }
        km
    }

    /// The command of the two-stroke shortcut `q`, if any.
    pub fn lookup_seq(&self, q: Seq) -> Option<usize> {
        self.seq_lookup.get(&q).copied().or_else(|| {
            (q[1].shift && is_symbol_key(q[1].key))
                .then(|| self.seq_lookup.get(&[q[0], q[1].without_shift()]).copied())
                .flatten()
        })
    }

    /// `ch` starts a two-stroke shortcut.
    pub fn is_prefix(&self, ch: Chord) -> bool {
        self.seq_lookup.keys().any(|q| q[0] == ch)
    }

    /// The command that has the two-stroke shortcut `q`.
    pub fn seq_owner(&self, q: Seq) -> Option<usize> {
        self.seq_lookup.get(&q).copied()
    }

    /// The command bound to a key event, if any: exact match first, then
    /// (for punctuation keys that need Shift on some layouts) without Shift.
    pub fn lookup(&self, ch: Chord) -> Option<usize> {
        self.lookup.get(&ch).copied().or_else(|| {
            (ch.shift && is_symbol_key(ch.key))
                .then(|| self.lookup.get(&ch.without_shift()).copied())
                .flatten()
        })
    }

    /// The command that has `ch`, for "already used by" notices.
    pub fn owner(&self, ch: Chord) -> Option<usize> {
        self.lookup.get(&ch).copied()
    }
}

/// The character AltGr plus the chord's key (and Shift) types on the
/// current keyboard layout, if any. Windows only: elsewhere AltGr is its
/// own modifier (ISO Level 3), not Ctrl+Alt, so it cannot clash.
#[cfg(windows)]
pub fn altgr_char(ch: &Chord) -> Option<char> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, MapVirtualKeyExW, ToUnicodeEx, VkKeyScanExW, MAPVK_VK_TO_VSC,
        VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU, VK_SHIFT,
    };
    let base = key_char(ch.key)?;
    // SAFETY: plain queries of the calling thread's keyboard layout; the
    // buffers are sized as passed. Flag 4 keeps the keyboard state (dead
    // keys) untouched. No input is sent.
    unsafe {
        let hkl = GetKeyboardLayout(0);
        let scan = VkKeyScanExW(base as u16, hkl);
        if scan == -1 {
            return None;
        }
        let vk = (scan & 0xff) as u32;
        let mut state = [0u8; 256];
        for k in [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU] {
            state[k as usize] = 0x80;
        }
        if ch.shift {
            state[VK_SHIFT as usize] = 0x80;
        }
        state[vk as usize] = 0x80;
        let sc = MapVirtualKeyExW(vk, MAPVK_VK_TO_VSC, hkl);
        let mut buf = [0u16; 8];
        let n = ToUnicodeEx(vk, sc, state.as_ptr(), buf.as_mut_ptr(), 8, 4, hkl);
        if n == 0 {
            return None;
        }
        let len = (n.unsigned_abs() as usize).min(buf.len());
        char::decode_utf16(buf[..len].iter().copied())
            .next()?
            .ok()
            .filter(|c| !c.is_control())
    }
}

#[cfg(not(windows))]
pub fn altgr_char(_: &Chord) -> Option<char> {
    None
}

/// The unshifted character of a printable key (letters lowercase).
#[cfg_attr(not(windows), allow(dead_code))]
fn key_char(k: Key) -> Option<char> {
    let name = k.name();
    let mut it = name.chars();
    match (it.next(), it.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
        _ => Some(match k {
            Key::Minus => '-',
            Key::Equals => '=',
            Key::Plus => '+',
            Key::Comma => ',',
            Key::Period => '.',
            Key::Semicolon => ';',
            Key::Colon => ':',
            Key::Slash => '/',
            Key::Backslash => '\\',
            Key::OpenBracket => '[',
            Key::CloseBracket => ']',
            Key::OpenCurlyBracket => '{',
            Key::CloseCurlyBracket => '}',
            Key::Backtick => '`',
            Key::Quote => '\'',
            Key::Pipe => '|',
            Key::Questionmark => '?',
            Key::Exclamationmark => '!',
            Key::Num0 => '0',
            Key::Num1 => '1',
            Key::Num2 => '2',
            Key::Num3 => '3',
            Key::Num4 => '4',
            Key::Num5 => '5',
            Key::Num6 => '6',
            Key::Num7 => '7',
            Key::Num8 => '8',
            Key::Num9 => '9',
            _ => return None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_alt_shortcuts_that_type_with_altgr_are_reported() {
        let f = Fixture::new();
        // Spanish layout: AltGr+E is €, AltGr+2 is @; AltGr+K types nothing.
        let es = |c: &Chord| match c.key {
            Key::E => Some('€'),
            Key::Num2 => Some('@'),
            _ => None,
        };
        let ov = Overrides::parse(
            r#"{"edit.dup": ["Ctrl+Alt+E", "Ctrl+Alt+K"], "file.save": "Ctrl+Alt+2"}"#,
        );
        let km = Keymap::resolve_with(&f.keys(), &ov, &es);
        assert_eq!(km.warnings.len(), 2, "{:?}", km.warnings);
        assert!(km
            .warnings
            .iter()
            .any(|w| w.contains("Ctrl+Alt+E") && w.contains('€')));
        assert!(km.warnings.iter().any(|w| w.contains('@')));
        // Still bound (a warning, not a refusal).
        assert_eq!(km.lookup(ch("Ctrl+Alt+E")), Some(5));
        // Defaults and shortcuts without both Ctrl and Alt are not checked.
        let mut f = Fixture::new();
        f.defaults.push(("x.find_all", vec![ch("Ctrl+Alt+E")]));
        let km = Keymap::resolve_with(
            &f.keys(),
            &Overrides::parse(r#"{"edit.dup": "Alt+E"}"#),
            &es,
        );
        assert!(km.warnings.is_empty(), "{:?}", km.warnings);
        assert_eq!(key_char(Key::Q), Some('q'));
        assert_eq!(key_char(Key::Num7), Some('7'));
        assert_eq!(key_char(Key::Quote), Some('\''));
        assert_eq!(key_char(Key::F5), None);
    }

    /// The real layout query never panics and only reports printable
    /// characters (its answers depend on the machine's layout).
    #[test]
    fn altgr_query_is_safe_on_any_layout() {
        for s in [
            "Ctrl+Alt+E",
            "Ctrl+Alt+2",
            "Ctrl+Alt+Shift+Q",
            "Ctrl+Alt+F5",
            "Ctrl+Alt+Up",
        ] {
            let r = altgr_char(&ch(s));
            eprintln!("{s}: {r:?}");
            if let Some(c) = r {
                assert!(!c.is_control(), "{s}: {c:?}");
            }
        }
    }

    fn ch(s: &str) -> Chord {
        Chord::parse(s).unwrap()
    }

    struct Fixture {
        defaults: Vec<(&'static str, Vec<Chord>)>,
        /// Default two-stroke shortcuts of `edit.dup`.
        seqs: Vec<Seq>,
    }

    impl Fixture {
        fn new() -> Fixture {
            Fixture {
                defaults: vec![
                    ("file.save", vec![ch("Ctrl+S")]),
                    ("file.save_as", vec![ch("Ctrl+Shift+S")]),
                    ("view.zoom_in", vec![ch("Ctrl+Plus"), ch("Ctrl+=")]),
                    ("search.goto_line", vec![ch("Ctrl+G")]),
                    ("edit.copy", vec![ch("Ctrl+C")]),
                    ("edit.dup", vec![]),
                ],
                seqs: vec![[ch("Ctrl+K"), ch("Ctrl+D")]],
            }
        }

        fn keys(&self) -> Vec<CommandKeys<'_>> {
            self.defaults
                .iter()
                .map(|(id, d)| CommandKeys {
                    id,
                    name: id,
                    defaults: d,
                    seqs: if *id == "edit.dup" { &self.seqs } else { &[] },
                })
                .collect()
        }

        fn resolve(&self, json: &str) -> Keymap {
            Keymap::resolve(&self.keys(), &Overrides::parse(json))
        }
    }

    #[test]
    fn defaults_apply_without_a_file() {
        let f = Fixture::new();
        let km = f.resolve("{}");
        assert!(km.warnings.is_empty(), "{:?}", km.warnings);
        assert_eq!(km.lookup(ch("Ctrl+S")), Some(0));
        assert_eq!(
            km.lookup(ch("Ctrl+Shift+S")),
            Some(1),
            "exact match, not Ctrl+S"
        );
        assert_eq!(km.lookup(ch("Ctrl+=")), Some(2));
        assert_eq!(km.lookup(ch("Ctrl+Q")), None);
        assert_eq!(km.chords[2].len(), 2);
    }

    #[test]
    fn shifted_symbols_fall_back_to_the_unshifted_chord() {
        let km = Fixture::new().resolve("{}");
        // US layout: "+" arrives as Ctrl+Shift+Plus.
        assert_eq!(km.lookup(ch("Ctrl+Shift+Plus")), Some(2));
        // Letters never do.
        assert_eq!(km.lookup(ch("Ctrl+Shift+G")), None);
    }

    #[test]
    fn overrides_replace_and_remove() {
        let f = Fixture::new();
        let km = f.resolve(r#"{"search.goto_line": "Ctrl+L", "file.save": [], "edit.dup": ["Ctrl+D", "Ctrl+Shift+D"]}"#);
        assert!(km.warnings.is_empty(), "{:?}", km.warnings);
        assert_eq!(km.lookup(ch("Ctrl+L")), Some(3));
        assert_eq!(km.lookup(ch("Ctrl+G")), None, "replaced, not added");
        assert_eq!(km.lookup(ch("Ctrl+S")), None, "removed");
        assert_eq!(km.lookup(ch("Ctrl+Shift+D")), Some(5));
        assert!(km.user[3] && km.user[0] && !km.user[1]);
        let null = f.resolve(r#"{"file.save": null}"#);
        assert_eq!(null.lookup(ch("Ctrl+S")), None);
    }

    #[test]
    fn user_bindings_take_shortcuts_from_defaults_silently() {
        let km = Fixture::new().resolve(r#"{"edit.dup": ["Ctrl+G"]}"#);
        assert!(km.warnings.is_empty(), "{:?}", km.warnings);
        assert_eq!(km.lookup(ch("Ctrl+G")), Some(5));
        assert!(km.chords[3].is_empty(), "goto lost its default");
    }

    #[test]
    fn conflicts_are_reported_and_first_wins() {
        let km = Fixture::new().resolve(r#"{"file.save": "Ctrl+K", "edit.dup": "Ctrl+K"}"#);
        assert_eq!(km.lookup(ch("Ctrl+K")), Some(0));
        assert_eq!(km.warnings.len(), 1, "{:?}", km.warnings);
        assert!(km.warnings[0].contains("Ctrl+K"));
        // Two defaults with the same shortcut (a bug) are reported too.
        let mut f = Fixture::new();
        f.defaults.push(("x.other", vec![ch("Ctrl+S")]));
        let km = f.resolve("{}");
        assert_eq!(km.lookup(ch("Ctrl+S")), Some(0));
        assert_eq!(km.warnings.len(), 1);
    }

    #[test]
    fn clipboard_shortcuts_are_reserved() {
        let km = Fixture::new().resolve(r#"{"edit.dup": "Ctrl+C"}"#);
        assert_eq!(km.warnings.len(), 1, "{:?}", km.warnings);
        assert!(km.warnings[0].contains("portapapeles"));
        assert_eq!(km.lookup(ch("Ctrl+C")), Some(4), "copy keeps it");
    }

    #[test]
    fn lenient_parsing_keeps_the_rest() {
        let f = Fixture::new();
        let json = r#"{
            "search.goto_line": ["Ctrl+L", "Ctrl+Nope", 7],
            "file.save": {"x": 1},
            "future.command": "Ctrl+J"
        }"#;
        let km = f.resolve(json);
        assert_eq!(km.lookup(ch("Ctrl+L")), Some(3));
        assert_eq!(
            km.lookup(ch("Ctrl+S")),
            Some(0),
            "bad entry ignored, default kept"
        );
        assert_eq!(km.lookup(ch("Ctrl+J")), None);
        assert_eq!(km.warnings.len(), 4, "{:?}", km.warnings);
        assert!(km.warnings.iter().any(|w| w.contains("future.command")));
        // Unknown and invalid entries survive a rebinding + save.
        let mut ov = Overrides::parse(json);
        ov.set("file.save_as", &[ch("Ctrl+Alt+S")]);
        let out: Value = serde_json::from_str(&ov.to_json()).unwrap();
        assert_eq!(out["future.command"], "Ctrl+J");
        assert_eq!(out["file.save"], serde_json::json!({"x": 1}));
        assert_eq!(out["file.save_as"], serde_json::json!(["Ctrl+Alt+S"]));
        ov.reset("file.save_as");
        assert!(ov.get("file.save_as").is_none());
    }

    #[test]
    fn two_stroke_shortcuts_resolve_and_never_hide_a_key() {
        let f = Fixture::new();
        let km = f.resolve("{}");
        let q = [ch("Ctrl+K"), ch("Ctrl+D")];
        assert_eq!(km.lookup_seq(q), Some(5));
        assert!(km.is_prefix(ch("Ctrl+K")) && !km.is_prefix(ch("Ctrl+D")));
        assert_eq!(km.lookup(ch("Ctrl+K")), None, "a prefix is not a key");
        // The user moves it, adds one with a plain second key, keeps the
        // single ones in the same entry.
        let km = f.resolve(r#"{"search.goto_line": ["Ctrl+G", "Ctrl+K, G"]}"#);
        assert_eq!(km.lookup_seq([ch("Ctrl+K"), ch("G")]), Some(3));
        assert_eq!(km.lookup(ch("Ctrl+G")), Some(3));
        assert_eq!(km.lookup_seq(q), Some(5), "defaults of others stay");
        assert!(km.warnings.is_empty(), "{:?}", km.warnings);
        // A prefix bound as a single shortcut keeps the single one.
        let km = f.resolve(r#"{"file.save": ["Ctrl+K"]}"#);
        assert_eq!(km.lookup(ch("Ctrl+K")), Some(0));
        assert_eq!(km.lookup_seq(q), None);
        assert!(
            km.warnings.iter().any(|w| w.contains("primera pulsación")),
            "{:?}",
            km.warnings
        );
        // Same sequence twice by the user: first wins, warned.
        let km = f.resolve(r#"{"file.save": "Ctrl+K, Ctrl+D", "file.save_as": "Ctrl+K, Ctrl+D"}"#);
        assert_eq!(km.lookup_seq(q), Some(0));
        assert_eq!(km.warnings.len(), 1, "{:?}", km.warnings);
        // Round trip through set_all.
        let mut ov = Overrides::parse("{}");
        ov.set_all("edit.dup", &[ch("Ctrl+Alt+D")], &[q]);
        let out: Value = serde_json::from_str(&ov.to_json()).unwrap();
        assert_eq!(
            out["edit.dup"],
            serde_json::json!(["Ctrl+Alt+D", "Ctrl+K, Ctrl+D"])
        );
        assert_eq!(ov.get_seqs("edit.dup"), Some(&[q][..]));
    }

    #[test]
    fn broken_files_fall_back_to_defaults() {
        let f = Fixture::new();
        for bad in ["{ nope", "[1, 2]", "\"Ctrl+S\""] {
            let ov = Overrides::parse(bad);
            assert!(ov.unreadable);
            let km = Keymap::resolve(&f.keys(), &ov);
            assert_eq!(km.warnings.len(), 1, "{bad}");
            assert_eq!(km.lookup(ch("Ctrl+S")), Some(0));
        }
    }
}
