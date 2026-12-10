//! Model Context Protocol (MCP) stdio server for Slim Android Emulator (Section 6.3).
//!
//! Each AI agent session spawns `slim-emu mcp` over stdio. On the first tool call (or explicit
//! `emulator_acquire`), the server binds an exclusive emulator lease via [`SessionProvider`],
//! routes all ADB/UI/agent tool calls exclusively to that session's VM, and releases the lease
//! automatically on EOF or shutdown.

pub mod server;
pub mod session;
pub mod tools;

pub use server::{run_stdio_server, serve_reader_writer, McpServer};
pub use session::{AcquireSessionRequest, BoundSession, SessionProvider, StaticSessionProvider};
pub use tools::tool_definitions;
