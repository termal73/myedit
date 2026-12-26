//! A plug-in with the EmEditor plug-in ABI (the seven `exports.def`
//! entry points), written from the public SDK, for testing My Edit's host
//! without EmEditor.
//!
//! `OnCommand` runs a JSON script of steps (each `{"op": ...}`) that send
//! `EE_*` messages to the frame and records the results, together with
//! every event received, to a JSON log:
//! * script: `MYEDIT_TESTPLUGIN_SCRIPT` (path to a JSON array);
//! * log: `MYEDIT_TESTPLUGIN_LOG` (rewritten after every command).
//!
//! Only meaningful on Windows; elsewhere the library is empty.

#[cfg(windows)]
mod imp;

#[cfg(windows)]
pub use imp::*;
