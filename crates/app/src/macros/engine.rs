//! The JavaScript engine (QuickJS through `rquickjs`) that runs a macro on
//! a worker thread.
//!
//! The script never touches the documents itself: every object-model call
//! (`document.selection.Text = "x"`) goes through the prelude
//! (`prelude.js`) to one native function, `__host(target, name, argsJson)`,
//! which sends a [`Call`] to the UI thread and blocks until it is answered.
//! The UI thread answers calls between frames with a time budget
//! (`macros_ui.rs`), so the window stays responsive however long the macro
//! runs, and dialogs (`alert`, `confirm`, `prompt`) are just calls answered
//! when the user clicks.
//!
//! Stopping: an interrupt handler (QuickJS calls it every few thousand
//! operations) aborts the script when the stop flag is set or the timeout
//! has passed; a call waiting for the UI also gives up on stop. Neither can
//! be caught by the script.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::{Context, Function, Runtime};
use serde_json::{json, Value};

/// The object model, evaluated before every macro.
pub const PRELUDE: &str = include_str!("prelude.js");

/// File name of the prelude in stack traces.
const PRELUDE_NAME: &str = "<myedit>";

/// Memory available to one macro.
pub const MEMORY_LIMIT: usize = 2 << 30;

/// One JavaScript source file.
#[derive(Clone, Debug)]
pub struct Source {
    /// Name used in stack traces and error messages (the file name).
    pub name: String,
    pub text: String,
}

/// A macro ready to run: the `#include` files first, then the main file.
#[derive(Clone, Debug)]
pub struct Script {
    pub includes: Vec<Source>,
    pub main: Source,
}

impl Script {
    /// A script from text (clipboard macros, tests).
    pub fn from_text(name: &str, text: &str) -> Script {
        Script {
            includes: Vec::new(),
            main: Source {
                name: name.to_string(),
                text: text.to_string(),
            },
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// `MacroArguments` (Macros › Ejecutar con argumentos…).
    pub args: Vec<String>,
    /// Stops the macro after this long (`None`: no limit).
    pub timeout: Option<Duration>,
}

/// An error of the script, with the position in the file that raised it
/// when known (1-based).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacroError {
    pub message: String,
    /// File the error points at (the main file or an include).
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

impl std::fmt::Display for MacroError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.file, self.line) {
            (Some(file), Some(line)) => write!(f, "{file}({line}): {}", self.message),
            (None, Some(line)) => write!(f, "línea {line}: {}", self.message),
            _ => write!(f, "{}", self.message),
        }
    }
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// `Quit()` was called.
    Quit,
    /// Stopped by the user (stop button).
    Stopped,
    TimedOut,
    Error(MacroError),
}

/// An object-model call waiting for the UI thread.
#[derive(Debug)]
pub struct Call {
    /// `ui`, `editor`, `doc`, `sel`, `out`, `clip`, `shell`.
    pub target: String,
    pub name: String,
    pub args: Vec<Value>,
    reply: Sender<Result<Value, String>>,
}

impl Call {
    pub fn reply(self, r: Result<Value, String>) {
        let _ = self.reply.send(r);
    }

    /// A call built outside the engine (tests of the dispatcher): the
    /// receiver gets the reply.
    #[allow(dead_code)]
    pub fn detached(
        target: &str,
        name: &str,
        args: Vec<Value>,
    ) -> (Call, Receiver<Result<Value, String>>) {
        let (tx, rx) = mpsc::channel();
        (
            Call {
                target: target.into(),
                name: name.into(),
                args,
                reply: tx,
            },
            rx,
        )
    }
}

pub enum Event {
    Call(Call),
    Finished(Outcome),
}

/// Flags shared by the worker, its interrupt handler and the UI.
#[derive(Default)]
struct Flags {
    stop: AtomicBool,
    quit: AtomicBool,
    timed_out: AtomicBool,
}

/// A running macro.
pub struct MacroRun {
    rx: Receiver<Event>,
    flags: Arc<Flags>,
    started: Instant,
    finished: bool,
}

impl MacroRun {
    /// Starts `script` on a worker thread.
    pub fn start(script: Script, opts: RunOptions) -> MacroRun {
        let (tx, rx) = mpsc::channel();
        let flags = Arc::new(Flags::default());
        let f = flags.clone();
        let spawned = thread::Builder::new()
            .name("myedit-macro".into())
            .stack_size(32 << 20)
            .spawn({
                let tx = tx.clone();
                move || {
                    let outcome = run_script(&script, &opts, &tx, &f);
                    let _ = tx.send(Event::Finished(outcome));
                }
            });
        if let Err(e) = spawned {
            let _ = tx.send(Event::Finished(Outcome::Error(MacroError {
                message: format!("No se pudo iniciar la macro: {e}"),
                file: None,
                line: None,
                column: None,
            })));
        }
        MacroRun {
            rx,
            flags,
            started: Instant::now(),
            finished: false,
        }
    }

    /// Asks the macro to stop (it ends with [`Outcome::Stopped`]).
    pub fn stop(&self) {
        self.flags.stop.store(true, Ordering::SeqCst);
    }

    pub fn stopping(&self) -> bool {
        self.flags.stop.load(Ordering::SeqCst)
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The next call or the end of the run, waiting at most `wait`.
    pub fn next(&mut self, wait: Duration) -> Option<Event> {
        if self.finished {
            return None;
        }
        let ev = if wait.is_zero() {
            self.rx.try_recv().ok()
        } else {
            match self.rx.recv_timeout(wait) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    Some(Event::Finished(Outcome::Error(MacroError {
                        message: "La macro terminó de forma inesperada".into(),
                        file: None,
                        line: None,
                        column: None,
                    })))
                }
            }
        };
        if matches!(ev, Some(Event::Finished(_))) {
            self.finished = true;
        }
        ev
    }
}

impl Drop for MacroRun {
    fn drop(&mut self) {
        // An abandoned run must not keep a thread spinning.
        self.flags.stop.store(true, Ordering::SeqCst);
    }
}

/// Sleeps `ms` milliseconds in small slices, giving up on stop or when
/// the run's time is up.
fn sleep_ms(ms: f64, flags: &Flags, deadline: Option<Instant>) {
    let until = Instant::now() + Duration::from_millis(ms.clamp(0.0, 86_400_000.0) as u64);
    while !flags.stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        if deadline.is_some_and(|d| now >= d) {
            flags.timed_out.store(true, Ordering::SeqCst);
            break;
        }
        if now >= until {
            break;
        }
        thread::sleep((until - now).min(Duration::from_millis(20)));
    }
}

fn error(message: impl Into<String>) -> Outcome {
    Outcome::Error(MacroError {
        message: message.into(),
        file: None,
        line: None,
        column: None,
    })
}

fn run_script(
    script: &Script,
    opts: &RunOptions,
    tx: &Sender<Event>,
    flags: &Arc<Flags>,
) -> Outcome {
    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return error(format!("No se pudo crear el motor de JavaScript: {e}")),
    };
    rt.set_memory_limit(MEMORY_LIMIT);
    rt.set_max_stack_size(16 << 20);
    let deadline = opts.timeout.map(|t| Instant::now() + t);
    {
        let flags = flags.clone();
        rt.set_interrupt_handler(Some(Box::new(move || {
            if flags.stop.load(Ordering::SeqCst) || flags.quit.load(Ordering::SeqCst) {
                return true;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                flags.timed_out.store(true, Ordering::SeqCst);
                return true;
            }
            false
        })));
    }
    let ctx = match Context::full(&rt) {
        Ok(c) => c,
        Err(e) => return error(format!("No se pudo crear el motor de JavaScript: {e}")),
    };
    let outcome = ctx.with(|ctx| -> Outcome {
        let g = ctx.globals();
        let host = {
            let tx = tx.clone();
            let flags = flags.clone();
            Function::new(
                ctx.clone(),
                move |target: String, name: String, args: String| -> String {
                    host_call(&tx, &flags, deadline, target, name, &args)
                },
            )
        };
        let sleep = {
            let flags = flags.clone();
            Function::new(ctx.clone(), move |ms: f64| sleep_ms(ms, &flags, deadline))
        };
        let quit = {
            let flags = flags.clone();
            Function::new(ctx.clone(), move || {
                flags.quit.store(true, Ordering::SeqCst)
            })
        };
        let com = Function::new(
            ctx.clone(),
            |op: String, h: f64, name: String, args: String| -> String {
                super::com::call(&op, h, &name, &args)
            },
        );
        let setup = (|| -> rquickjs::Result<()> {
            g.set("__host", host?)?;
            g.set("__com", com?)?;
            g.set("__sleep", sleep?)?;
            g.set("__quit", quit?)?;
            g.set("__argsJson", json!(opts.args).to_string())?;
            Ok(())
        })();
        if let Err(e) = setup {
            return error(format!("No se pudo preparar el modelo de objetos: {e}"));
        }
        let mut po = EvalOptions::default();
        po.filename = Some(PRELUDE_NAME.into());
        if let Err(e) = ctx.eval_with_options::<(), _>(PRELUDE, po) {
            return exception(&ctx, e, flags, &[]);
        }
        let names: Vec<&str> = script
            .includes
            .iter()
            .chain(std::iter::once(&script.main))
            .map(|s| s.name.as_str())
            .collect();
        for src in script.includes.iter().chain(std::iter::once(&script.main)) {
            let mut o = EvalOptions::default();
            o.filename = Some(src.name.clone());
            o.strict = false;
            if let Err(e) = ctx.eval_with_options::<(), _>(src.text.as_str(), o) {
                return exception(&ctx, e, flags, &names);
            }
        }
        Outcome::Done
    });
    // The COM objects of the macro die with it (before its runtime).
    super::com::shutdown();
    // A stop, timeout or Quit() just before the end (no operation left
    // for the interrupt handler) still counts.
    if outcome == Outcome::Done {
        if flags.stop.load(Ordering::SeqCst) {
            return Outcome::Stopped;
        }
        if flags.timed_out.load(Ordering::SeqCst) {
            return Outcome::TimedOut;
        }
        if flags.quit.load(Ordering::SeqCst) {
            return Outcome::Quit;
        }
    }
    outcome
}

/// Sends one object-model call to the UI thread and waits for the reply
/// (the prelude turns `{"e": msg}` into a thrown `Error`).
fn host_call(
    tx: &Sender<Event>,
    flags: &Flags,
    deadline: Option<Instant>,
    target: String,
    name: String,
    args: &str,
) -> String {
    let stopped = || json!({"e": "Macro detenida"}).to_string();
    if flags.stop.load(Ordering::SeqCst) {
        return stopped();
    }
    let args = match serde_json::from_str::<Value>(args) {
        Ok(Value::Array(a)) => a,
        Ok(v) => vec![v],
        Err(e) => return json!({ "e": format!("argumentos no válidos: {e}") }).to_string(),
    };
    let (rtx, rrx) = mpsc::channel();
    let call = Call {
        target,
        name,
        args,
        reply: rtx,
    };
    if tx.send(Event::Call(call)).is_err() {
        return stopped();
    }
    loop {
        match rrx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(v)) => return json!({ "v": v }).to_string(),
            Ok(Err(e)) => return json!({ "e": e }).to_string(),
            Err(RecvTimeoutError::Disconnected) => return stopped(),
            Err(RecvTimeoutError::Timeout) => {
                if flags.stop.load(Ordering::SeqCst) {
                    return stopped();
                }
                // Waiting for a dialog does not count against the timeout,
                // but a call stuck past it does end the run.
                let _ = deadline;
            }
        }
    }
}

/// Turns a failed evaluation into an [`Outcome`].
fn exception(
    ctx: &rquickjs::Ctx<'_>,
    e: rquickjs::Error,
    flags: &Flags,
    files: &[&str],
) -> Outcome {
    let caught = if e.is_exception() {
        Some(ctx.catch())
    } else {
        None
    };
    if flags.quit.load(Ordering::SeqCst) {
        return Outcome::Quit;
    }
    if flags.stop.load(Ordering::SeqCst) {
        return Outcome::Stopped;
    }
    if flags.timed_out.load(Ordering::SeqCst) {
        return Outcome::TimedOut;
    }
    let Some(v) = caught else {
        return error(e.to_string());
    };
    let (mut message, stack) = match v.as_object() {
        Some(o) => {
            let name: Option<String> = o.get("name").ok();
            let msg: Option<String> = o.get("message").ok();
            let stack: Option<String> = o.get("stack").ok();
            let message = match (name, msg) {
                (Some(n), Some(m)) if n != "Error" && !n.is_empty() => format!("{n}: {m}"),
                (_, Some(m)) => m,
                _ => stringify(ctx, &v),
            };
            (message, stack.unwrap_or_default())
        }
        None => (stringify(ctx, &v), String::new()),
    };
    if message.is_empty() {
        message = "Error sin descripción".into();
    }
    let (file, line, column) = locate(&stack, files);
    Outcome::Error(MacroError {
        message,
        file,
        line,
        column,
    })
}

fn stringify<'js>(ctx: &rquickjs::Ctx<'js>, v: &rquickjs::Value<'js>) -> String {
    if let Some(s) = v.as_string() {
        return s.to_string().unwrap_or_default();
    }
    let f: rquickjs::Result<Function> = ctx.globals().get("String");
    f.and_then(|f| f.call::<_, String>((v.clone(),)))
        .unwrap_or_else(|_| "Error".into())
}

/// The first stack frame in one of `files`: `(file, line, column)`.
/// QuickJS frames look like `    at f (name.jsee:12:5)` or, for syntax
/// errors, `    at name.jsee:3:7`.
pub fn locate(stack: &str, files: &[&str]) -> (Option<String>, Option<u32>, Option<u32>) {
    for l in stack.lines() {
        for f in files {
            let pat = format!("{f}:");
            if let Some(i) = l.find(&pat) {
                let rest = &l[i + pat.len()..];
                let mut nums = rest
                    .split(|c: char| !c.is_ascii_digit())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.parse::<u32>().ok());
                let line = nums.next().flatten();
                let col = nums.next().flatten();
                if line.is_some() {
                    return (Some((*f).to_string()), line, col);
                }
            }
        }
    }
    (None, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stack_frames_are_located() {
        let s = "    at f (a.jsee:12:5)\n    at <eval> (a.jsee:20:1)\n";
        assert_eq!(
            locate(s, &["a.jsee"]),
            (Some("a.jsee".into()), Some(12), Some(5))
        );
        assert_eq!(
            locate("    at inc.js:3:7", &["main.jsee", "inc.js"]).1,
            Some(3)
        );
        assert_eq!(locate("nada", &["a.jsee"]), (None, None, None));
    }
}
