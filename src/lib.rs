//! Yania — a native desktop Markdown knowledge base with an embedded incremental vector index
//! and a loopback MCP server.
//!
//! The library is intentionally UI-agnostic: Milestone 3's AppKit/Win32 layer talks to the same
//! [`auth::AuthService`], [`dao::YaniaDao`] and [`indexer`] types this crate tests in isolation.

pub mod auth;
pub mod bench;
pub mod catalog;
pub mod chunker;
pub mod config;
pub mod dao;
pub mod embedder;
pub mod error;
pub mod fs;
pub mod indexer;
pub mod mcp;
pub mod store;

pub use error::{Result, YaniaError};
