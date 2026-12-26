//! Macros compatible with EmEditor's JavaScript macros (`.jsee`).
//!
//! * [`engine`]: QuickJS on a worker thread; object-model calls are sent
//!   to the UI thread and stopped by an interrupt handler.
//! * `prelude.js`: the EmEditor object model (`editor`, `document`,
//!   `document.selection`, `OutputBar`, `alert`...) as thin forwarders.
//! * [`model`]: the answers to those calls against a [`model::Host`].
//! * [`source`]: reading `.jsee` files (UTF-16, `#` directives, includes).
//! * [`library`]: the macro folders, settings and dynamic commands.
//! * [`recorder`]: turns what the user types into a `.jsee` script.
//! * [`eeids`]: EmEditor command ids mapped to registry commands.
//! * [`com`]: `ActiveXObject` (late-bound COM objects, Windows only).
//!
//! The application side (menu, panels, dialogs, recording hooks) is
//! `app/macros_ui.rs`.

// `Editor::set_selection_ranges(doc, &[anchor..head], 0)`: a list with one
// selection, not a range to collect.
#![allow(clippy::single_range_in_vec_init)]

pub mod com;
pub mod eeids;
pub mod engine;
pub mod library;
pub mod model;
pub mod recorder;
pub mod source;

#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use serde_json::Value;

use engine::{Call, Event, MacroRun};
pub use engine::{Outcome, RunOptions, Script};
use model::{Ask, Dispatch, Host, Session};

/// A call that could not be answered yet.
enum Pending {
    Ask(Ask),
    Wait,
}

/// A macro run plus its object-model session: [`Runner::pump`] answers
/// calls against a host for a bounded time (one UI frame).
pub struct Runner {
    run: MacroRun,
    pub session: Session,
    /// File name (for messages).
    pub name: String,
    pending: Option<(Call, Pending)>,
}

impl Runner {
    pub fn start(script: Script, opts: RunOptions, one_undo: bool) -> Runner {
        let name = script.main.name.clone();
        Runner {
            run: MacroRun::start(script, opts),
            session: Session::new(one_undo),
            name,
            pending: None,
        }
    }

    pub fn stop(&mut self) {
        self.run.stop();
        if let Some((c, _)) = self.pending.take() {
            c.reply(Err("Macro detenida".into()));
        }
    }

    pub fn stopping(&self) -> bool {
        self.run.stopping()
    }

    pub fn elapsed(&self) -> Duration {
        self.run.elapsed()
    }

    /// The question the macro waits for (alert, confirm, prompt).
    pub fn question(&self) -> Option<&Ask> {
        match &self.pending {
            Some((_, Pending::Ask(a))) => Some(a),
            _ => None,
        }
    }

    /// Answers the pending question.
    pub fn answer(&mut self, v: Value) {
        if let Some((c, Pending::Ask(_))) = self.pending.take() {
            c.reply(Ok(v));
        }
    }

    fn handle(&mut self, host: &mut dyn Host, c: Call) -> bool {
        match model::dispatch(host, &mut self.session, &c.target, &c.name, &c.args) {
            Dispatch::Reply(r) => {
                c.reply(r);
                true
            }
            Dispatch::Ask(a) => {
                self.pending = Some((c, Pending::Ask(a)));
                false
            }
            Dispatch::Wait => {
                self.pending = Some((c, Pending::Wait));
                false
            }
        }
    }

    /// Answers calls for up to `budget`. Returns the outcome once the
    /// macro has finished (the session's undo groups are closed then).
    pub fn pump(&mut self, host: &mut dyn Host, budget: Duration) -> Option<Outcome> {
        let deadline = Instant::now() + budget;
        loop {
            match self.pending.take() {
                Some((c, Pending::Wait)) => {
                    if !self.handle(host, c) {
                        // Still waiting (or now asking): next frame.
                        return None;
                    }
                }
                Some(p @ (_, Pending::Ask(_))) => {
                    self.pending = Some(p);
                    return None;
                }
                None => {}
            }
            let now = Instant::now();
            let left = deadline.saturating_duration_since(now);
            match self.run.next(left.min(Duration::from_millis(2))) {
                Some(Event::Call(c)) => {
                    if !self.handle(host, c) && matches!(self.pending, Some((_, Pending::Wait))) {
                        return None;
                    }
                }
                Some(Event::Finished(o)) => {
                    self.session.finish(host);
                    return Some(o);
                }
                None => {
                    if self.run.is_finished() || Instant::now() >= deadline {
                        return None;
                    }
                }
            }
        }
    }
}

/// Human-readable end of a run, for the status bar and the output panel.
pub fn outcome_text(name: &str, o: &Outcome, elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    match o {
        Outcome::Done | Outcome::Quit => format!("Macro «{name}» terminada ({secs:.2} s)"),
        Outcome::Stopped => format!("Macro «{name}» detenida"),
        Outcome::TimedOut => {
            format!("Macro «{name}» detenida: se superó el tiempo máximo ({secs:.0} s)")
        }
        Outcome::Error(e) => format!("Error en la macro: {e}"),
    }
}
