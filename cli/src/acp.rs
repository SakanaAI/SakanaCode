//! The Agent Client Protocol (v1), for an editor or another host app to drive
//! Sakana Code as its coding agent.
//!
//! [`rpc`] is the JSON-RPC framing.

// Nothing serves the protocol yet, so the framing has no caller.
#[allow(dead_code)]
mod rpc;
