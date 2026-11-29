//! Shared GPUI-free agent control layer and local-only MCP transport (decision 0040).
//!
//! - [`control`]: tool schemas, bounded serializers, the [`Untrusted`] data envelope, and the
//!   JSON-RPC 2.0 / MCP request dispatcher shared by the local MCP server and any future in-app
//!   assistant.
//! - [`protocol`]: newline-delimited JSON-RPC 2.0 framing with a strict [`MAX_FRAME_BYTES`] cap
//!   and the internal IPC token handshake.
//! - [`ipc`]: OS-local IPC transport with no TCP port (Windows Named Pipe with current-user-only
//!   DACL + `FILE_FLAG_FIRST_PIPE_INSTANCE`; Unix domain socket in a `0700` dir with `0600`
//!   permissions + `peer_cred` UID check), plus per-run 256-bit session tokens.
//! - [`server`]: in-app listener running on its own dedicated Tokio runtime thread (decision 0001).
//! - [`bridge`]: thin stdio ↔ local-IPC proxy for the `lines mcp` subcommand.

pub mod bridge;
pub mod control;
pub mod ipc;
pub mod protocol;
pub mod server;

pub use bridge::{BridgeConfig, run_stdio_bridge};
pub use control::{AppMeta, ClientKind, ControlLayer, Scope, ToolDef, Untrusted};
pub use ipc::{Endpoint, PeerInfo, TokenFile, default_endpoint, default_token_path};
pub use protocol::{MAX_FRAME_BYTES, PROTOCOL_VERSION};
pub use server::{AgentServer, ServerConfig};
