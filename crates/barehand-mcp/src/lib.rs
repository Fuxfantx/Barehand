//! The MCP client behind the shell tool's `barehand mcp` helpers.
//!
//! A session with MCP servers is told their names in its first message. The model lists a
//! server's tools with `barehand -u <server>`, and calls a tool with
//! `barehand -u <server> <tool> [JSON]`. No tool schema lives in the model's
//! context until it asks for one. The shell tool remains the only tool.
//!
//! A stdio server is started for each helper call and spoken to over JSON-RPC lines; an HTTP
//! server is reached with one POST per message, accepting JSON or an event stream. Both
//! transports implement the same [`Transport`] trait, so the [`Client`] protocol is shared.
//! An HTTP server that answers 401 can sign the person in through OAuth ([`oauth`]).

#![forbid(unsafe_code)]

mod auth;
mod client;
mod http;
pub mod oauth;
mod result;
mod spec;
mod stdio;

use std::fmt;

pub use client::{Client, PROTOCOL, Transport};
pub use result::result_text;
pub use spec::{expand, format_command_line, format_pairs, is_valid_server_name, parse_command_line, parse_pairs};

/// What went wrong talking to an MCP server, in words for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpError(pub String);

impl McpError {
    /// Build an error.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for McpError {}
