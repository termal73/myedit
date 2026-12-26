//! Settings of the panels and web content features (`"panels"` in
//! `settings.json`) and the configurable memory / thread limits of
//! Preferencias › Paneles y memoria, applied process-wide through
//! [`apply_limits`] (atomics read by find all, the clipboard history, the
//! highlighting caches and the parallel scans).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use serde::{Deserialize, Deserializer, Serialize};

pub const DEFAULT_PREVIEW_MB: u32 = 4;
pub const MAX_PREVIEW_MB: u32 = 64;
pub const DEFAULT_TAIL_MS: u32 = 500;
pub const DEFAULT_BOOKMARK_DAYS: u32 = 30;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PanelSettings {
    /// Smooth scrolling (wheel and page keys).
    pub smooth_scroll: bool,
    /// Vista previa: shown.
    pub preview_open: bool,
    /// Vista previa: follows the editor's scroll.
    pub preview_sync: bool,
    /// Largest document the preview renders (MB).
    pub preview_max_mb: u32,
    /// Documentos abiertos panel shown.
    pub open_docs_open: bool,
    /// Barra de notificaciones shown.
    pub notifications_open: bool,
    /// Milliseconds between polls of followed files.
    pub tail_interval_ms: u32,
    /// Days the bookmarks of closed files are kept (0: not kept).
    pub bookmark_days: u32,
    /// Undo history in memory per document (MB).
    pub undo_memory_mb: u32,
    /// Undo history spilled to disk per document (MB).
    pub undo_disk_mb: u32,
    /// Matches stored by "Buscar todas" (millions).
    pub find_all_millions: u32,
    /// Bytes kept by the clipboard history (MB).
    pub clip_history_mb: u32,
    /// Highlighting checkpoints kept per document (thousands).
    pub highlight_kcheckpoints: u32,
    /// Threads of parallel scans (0: one per core).
    pub threads: u32,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Default for PanelSettings {
    fn default() -> Self {
        PanelSettings {
            smooth_scroll: true,
            preview_open: false,
            preview_sync: true,
            preview_max_mb: DEFAULT_PREVIEW_MB,
            open_docs_open: false,
            notifications_open: false,
            tail_interval_ms: DEFAULT_TAIL_MS,
            bookmark_days: DEFAULT_BOOKMARK_DAYS,
            undo_memory_mb: (myedit_core::DEFAULT_UNDO_LIMIT >> 20) as u32,
            undo_disk_mb: (myedit_core::DEFAULT_UNDO_DISK_LIMIT >> 20) as u32,
            find_all_millions: (myedit_core::DEFAULT_RESULT_CAP / 1_000_000) as u32,
            clip_history_mb: (crate::clip_history::DEFAULT_TOTAL_BYTES >> 20) as u32,
            highlight_kcheckpoints: (crate::highlight::DEFAULT_CHECKPOINTS / 1000) as u32,
            threads: 0,
            extra: serde_json::Map::new(),
        }
    }
}

/// Each known key is read on its own: a bad value keeps its default and
/// never resets the others; unknown keys are kept.
impl<'de> Deserialize<'de> for PanelSettings {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut m = serde_json::Map::<String, serde_json::Value>::deserialize(d)?;
        let mut s = PanelSettings::default();
        macro_rules! take {
            ($($f:ident),*) => {$(
                if let Some(v) = m.remove(stringify!($f)) {
                    if let Ok(x) = serde_json::from_value(v) {
                        s.$f = x;
                    }
                }
            )*};
        }
        take!(
            smooth_scroll,
            preview_open,
            preview_sync,
            preview_max_mb,
            open_docs_open,
            notifications_open,
            tail_interval_ms,
            bookmark_days,
            undo_memory_mb,
            undo_disk_mb,
            find_all_millions,
            clip_history_mb,
            highlight_kcheckpoints,
            threads
        );
        s.extra = m;
        s.clamp();
        Ok(s)
    }
}

impl PanelSettings {
    /// Keeps every value in its accepted range.
    pub fn clamp(&mut self) {
        self.preview_max_mb = self.preview_max_mb.clamp(1, MAX_PREVIEW_MB);
        self.tail_interval_ms = self.tail_interval_ms.clamp(100, 60_000);
        self.bookmark_days = self.bookmark_days.min(3650);
        self.undo_memory_mb = self.undo_memory_mb.clamp(1, 64 << 10);
        self.undo_disk_mb = self.undo_disk_mb.min(1 << 20);
        self.find_all_millions = self.find_all_millions.clamp(1, 1000);
        self.clip_history_mb = self.clip_history_mb.clamp(1, 1024);
        self.highlight_kcheckpoints = self.highlight_kcheckpoints.clamp(1, 10_000);
        self.threads = self.threads.min(256);
    }

    pub fn undo_memory_bytes(&self) -> u64 {
        u64::from(self.undo_memory_mb) << 20
    }

    pub fn undo_disk_bytes(&self) -> u64 {
        u64::from(self.undo_disk_mb) << 20
    }

    pub fn preview_max_bytes(&self) -> u64 {
        u64::from(self.preview_max_mb) << 20
    }
}

// ----------------------------------------------------------------------
// Process-wide limits
// ----------------------------------------------------------------------

static THREADS: AtomicUsize = AtomicUsize::new(0);

/// Worker threads of "Buscar en archivos" (0: automatic).
pub fn grep_threads() -> usize {
    THREADS.load(Ordering::Relaxed)
}

static FIND_ALL_CAP: AtomicU64 = AtomicU64::new(myedit_core::DEFAULT_RESULT_CAP);
static CLIP_TOTAL: AtomicUsize = AtomicUsize::new(crate::clip_history::DEFAULT_TOTAL_BYTES);
static HL_CHECKPOINTS: AtomicUsize = AtomicUsize::new(crate::highlight::DEFAULT_CHECKPOINTS);

/// Matches stored by "Buscar todas" (counting goes on past it).
pub fn find_all_cap() -> u64 {
    FIND_ALL_CAP.load(Ordering::Relaxed)
}

/// Bytes the clipboard history keeps.
pub fn clip_total_bytes() -> usize {
    CLIP_TOTAL.load(Ordering::Relaxed)
}

/// Highlighting checkpoints kept per document.
pub fn highlight_checkpoints() -> usize {
    HL_CHECKPOINTS.load(Ordering::Relaxed)
}

/// Makes `s`'s limits the current ones (the undo budgets are per
/// document and applied by the app to each tab).
pub fn apply_limits(s: &PanelSettings) {
    FIND_ALL_CAP.store(
        u64::from(s.find_all_millions) * 1_000_000,
        Ordering::Relaxed,
    );
    CLIP_TOTAL.store((s.clip_history_mb as usize) << 20, Ordering::Relaxed);
    HL_CHECKPOINTS.store(
        (s.highlight_kcheckpoints as usize) * 1000,
        Ordering::Relaxed,
    );
    THREADS.store(s.threads as usize, Ordering::Relaxed);
    myedit_core::set_max_threads(s.threads as usize);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lenient_values_and_unknown_keys() {
        let s: PanelSettings = serde_json::from_str(
            r#"{"smooth_scroll": false, "preview_max_mb": "x", "tail_interval_ms": 5,
                "bookmark_days": 7, "futuro": 1}"#,
        )
        .unwrap();
        assert!(!s.smooth_scroll);
        assert_eq!(s.preview_max_mb, DEFAULT_PREVIEW_MB);
        assert_eq!(s.tail_interval_ms, 100);
        assert_eq!(s.bookmark_days, 7);
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["futuro"], 1);
        let back: PanelSettings = serde_json::from_value(out).unwrap();
        assert_eq!(back, s);
        // Nested in the settings: a non-object keeps the defaults.
        let all: crate::settings::Settings =
            serde_json::from_str(r#"{"panels": 3, "word_wrap": true}"#).unwrap();
        assert_eq!(all.panels, PanelSettings::default());
        assert!(all.word_wrap);
    }

    #[test]
    fn limits_apply() {
        let s = PanelSettings {
            find_all_millions: 2,
            clip_history_mb: 3,
            // (the highlighting tests run in parallel: left at its default)
            ..Default::default()
        };
        apply_limits(&s);
        assert_eq!(find_all_cap(), 2_000_000);
        assert_eq!(clip_total_bytes(), 3 << 20);
        assert_eq!(
            highlight_checkpoints(),
            crate::highlight::DEFAULT_CHECKPOINTS
        );
        apply_limits(&PanelSettings::default());
        assert_eq!(find_all_cap(), myedit_core::DEFAULT_RESULT_CAP);
    }
}
