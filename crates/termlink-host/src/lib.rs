//! TermLink Core host (design v2.1, N1).
//!
//! Core is the session-owning process added by the direction
//! change to a shared human/AI terminal execution base: human
//! ConPTY sessions live here so they survive GUI restarts, Codex
//! sessions register here from the Proxy, and authoritative VT
//! state is kept here for reconnect restoration. It runs as the
//! `core` role of the single executable, starts on demand, is a
//! single instance, and exits when no session is running and no
//! GUI is connected.
//!
//! Boundaries kept from the design: Core never launches Codex
//! commands (approval/sandbox attribution stays with the Proxy),
//! Proxy connections cannot reach human execution APIs, and a
//! sandbox-side Proxy never starts Core itself.

pub mod client;
pub mod console;
pub mod job;
pub mod ledger;
pub mod mcp;
pub mod pipe;
pub mod protocol;
pub mod server;
pub mod tabs;
pub mod vt;

pub use client::{ensure_core, CoreClient};
pub use ledger::{SessionKind, SessionRecord, SessionState};
pub use mcp::{run_mcp, McpOptions, McpServer};
pub use pipe::DEFAULT_PIPE_NAME;
pub use protocol::{Role, PROTOCOL_VERSION};
pub use server::{run_core, CoreOptions, CoreOutcome};
pub use tabs::{aggregate_tabs, TabConfig, TabGroup};
pub use vt::{GridSnapshot, SnapshotBundle, VtState};
