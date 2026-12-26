//! Host for EmEditor-compatible plug-ins in My Edit (Windows x64).
//!
//! Implemented only from Emurasoft's public, MIT-licensed plug-in SDK
//! (`third_party/emeditor-plugin-sdk`: `plugin.h`, `etlframe.h`,
//! `exports.def`) and the public Plug-in Reference. No EmEditor binaries
//! are bundled: plug-ins (and the localisation DLLs some of them need) load
//! in place from the user's own installation folder.
//!
//! * [`sdk`]: SDK constants (generated), [`ffi`]: SDK structures.
//! * [`ops`]: editor semantics of the `EE_*` messages (platform-neutral).
//! * `win`: the Windows host (window topology, SEH barrier, loader,
//!   dispatcher). On other platforms a no-op stub keeps the API.

pub mod config;
pub mod editor;
pub mod ffi;
pub mod ops;
pub mod pe;
pub mod regstore;
pub mod sdk;
pub mod text16;
pub mod types;

pub use config::PluginConfig;
pub use editor::{
    DocId, EditorAccess, EditorColors, EditorHost, HostCommand, StatusKind, ViewMetrics,
};
pub use types::*;

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::*;
