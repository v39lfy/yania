//! Yania — a native desktop Markdown knowledge base with an embedded incremental vector index
//! and a loopback MCP server.
//!
//! The shared [`ui::controller::AppController`] owns the same [`auth::AuthService`],
//! [`dao::YaniaDao`] and [`indexer`] used by headless commands; the platform AppKit/Win32 layers
//! only translate [`ui::UiCommand`] / [`ui::UiEvent`] to native controls.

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
pub mod ui;
pub mod updater;

pub use error::{Result, YaniaError};
