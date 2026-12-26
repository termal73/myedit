//! Code intelligence for My Edit, independent of the UI:
//!
//! * [`client`]: Language Server Protocol client (JSON-RPC over the
//!   server's stdio, worker threads, `initialize` handshake);
//! * [`config`]: well-known servers, user overrides, `PATH` lookup;
//! * [`position`] / [`sync`]: UTF-16 (or UTF-8/32) positions and
//!   incremental document synchronisation;
//! * [`types`]: the LSP results the editor shows;
//! * [`snippet`] / [`snippet_file`]: VS Code-compatible snippets;
//! * [`ctags`], [`tagjump`], [`words`]: fallbacks that need no server.

pub mod client;
pub mod config;
pub mod ctags;
pub mod jsonrpc;
pub mod position;
pub mod remote;
pub mod snippet;
pub mod snippet_file;
pub mod sync;
pub mod tagjump;
pub mod types;
pub mod uri;
pub mod words;

pub use client::{Capabilities, Client, Event, State};
pub use config::ServerConfig;
pub use position::{LineIndex, LspRange, Position, PositionEncoding};
