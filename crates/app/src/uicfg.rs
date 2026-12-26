//! Interface customisation kept in `settings.json` (`"ui"`): language,
//! main toolbar, function bar, custom toolbars, the editor's context menu,
//! user menus and the commands hidden from the menus. Lists hold command
//! ids; `"-"` is a separator. Ids unknown to this build are kept (and
//! skipped when drawn), so a newer or older version never loses them.

use serde::{Deserialize, Deserializer, Serialize};

/// A separator in a toolbar or menu list.
pub const SEPARATOR: &str = "-";

/// Most custom toolbars and user menus.
pub const MAX_BARS: usize = 8;

/// Language of the interface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    Es,
    En,
}

/// A named list of commands: a custom toolbar or a user menu.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandList {
    pub name: String,
    /// Shown (custom toolbars; user menus are always in the menu bar).
    pub shown: bool,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    #[serde(deserialize_with = "lenient")]
    pub language: Language,
    /// The main toolbar is shown.
    #[serde(deserialize_with = "lenient_true")]
    pub toolbar: bool,
    #[serde(deserialize_with = "lenient_items")]
    pub toolbar_items: Vec<String>,
    /// The function bar (F1-F12 with the modifiers held) is shown.
    #[serde(deserialize_with = "lenient")]
    pub function_bar: bool,
    #[serde(deserialize_with = "lenient")]
    pub custom_bars: Vec<CommandList>,
    /// The editor's context menu (right click, Shift+F10).
    #[serde(deserialize_with = "lenient_context")]
    pub context_menu: Vec<String>,
    /// Menus of the user's own, after the standard ones (and in
    /// "Menú de usuario", Ctrl+K, M).
    #[serde(deserialize_with = "lenient")]
    pub user_menus: Vec<CommandList>,
    /// Commands left out of the standard menus (still in the palette and
    /// their shortcuts).
    #[serde(deserialize_with = "lenient")]
    pub hidden_menu_items: Vec<String>,
    /// Keys this version does not know: kept and written back on save.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

pub fn default_toolbar() -> Vec<String> {
    [
        "file.new",
        "file.open",
        "file.save",
        SEPARATOR,
        "edit.undo",
        "edit.redo",
        SEPARATOR,
        "edit.cut",
        "edit.copy",
        "edit.paste",
        SEPARATOR,
        "search.find",
        "search.replace",
        "grep.find",
        SEPARATOR,
        "view.word_wrap",
        "view.show_whitespace",
        "window.split_horizontal",
        SEPARATOR,
        "tools.command_palette",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub fn default_context_menu() -> Vec<String> {
    [
        "edit.undo",
        "edit.redo",
        SEPARATOR,
        "edit.cut",
        "edit.copy",
        "edit.paste",
        SEPARATOR,
        "edit.select_all",
        "edit.select_word",
        "edit.select_line",
        SEPARATOR,
        "edit.toggle_comment",
        "convert.upper",
        "convert.lower",
        SEPARATOR,
        "search.find",
        "search.find_word_next",
        "bookmark.toggle",
        SEPARATOR,
        "code.goto_definition",
        "edit.open_link",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

impl Default for UiSettings {
    fn default() -> Self {
        UiSettings {
            language: Language::Es,
            toolbar: true,
            toolbar_items: default_toolbar(),
            function_bar: false,
            custom_bars: Vec::new(),
            context_menu: default_context_menu(),
            user_menus: Vec::new(),
            hidden_menu_items: Vec::new(),
            extra: serde_json::Map::new(),
        }
    }
}

fn lenient<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    let v = serde_json::Value::deserialize(d)?;
    Ok(T::deserialize(v).unwrap_or_default())
}

fn lenient_true<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(bool::deserialize(v).unwrap_or(true))
}

fn lenient_list<'de, D: Deserializer<'de>>(
    d: D,
    default: fn() -> Vec<String>,
) -> Result<Vec<String>, D::Error> {
    let v = serde_json::Value::deserialize(d)?;
    Ok(match v {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|i| i.as_str().map(str::to_string))
            .collect(),
        _ => default(),
    })
}

fn lenient_items<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    lenient_list(d, default_toolbar)
}

fn lenient_context<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    lenient_list(d, default_context_menu)
}

/// Moves item `i` of `list` by `delta` (-1 up, +1 down); false at an end.
pub fn move_item<T>(list: &mut [T], i: usize, delta: isize) -> bool {
    let j = i as isize + delta;
    if i >= list.len() || j < 0 || j as usize >= list.len() {
        return false;
    }
    list.swap(i, j as usize);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_lenient_parsing() {
        let s: UiSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, UiSettings::default());
        assert!(s.toolbar && !s.function_bar);
        assert_eq!(s.language, Language::Es);
        let s: UiSettings = serde_json::from_str(
            r#"{"language": "en", "toolbar": "x", "toolbar_items": ["file.new", 3, "-"],
                "context_menu": 7, "user_menus": [{"name": "Mío", "items": ["edit.undo"]}],
                "future": [1]}"#,
        )
        .unwrap();
        assert_eq!(s.language, Language::En);
        assert!(s.toolbar, "bad value -> default");
        assert_eq!(s.toolbar_items, ["file.new", "-"]);
        assert_eq!(s.context_menu, default_context_menu());
        assert_eq!(s.user_menus[0].name, "Mío");
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["future"], serde_json::json!([1]));
        assert_eq!(out["language"], "en");
        let s: UiSettings = serde_json::from_str(r#"{"language": "klingon"}"#).unwrap();
        assert_eq!(s.language, Language::Es);
    }

    #[test]
    fn items_move_within_bounds() {
        let mut v = vec![1, 2, 3];
        assert!(move_item(&mut v, 0, 1));
        assert_eq!(v, [2, 1, 3]);
        assert!(!move_item(&mut v, 0, -1));
        assert!(!move_item(&mut v, 2, 1));
        assert!(!move_item(&mut v, 9, -1));
    }
}
