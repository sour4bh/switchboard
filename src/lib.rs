//! switchboard — unified local LLM gateway.
//!
//! Library surface shared by the `switchboard` binary and the integration tests.

pub mod auth;
pub mod config;
pub mod eventlog;
pub mod flush;
pub mod format;
pub mod ir;
pub mod lineage;
pub mod proxy;
pub mod refresher;
pub mod state;
pub mod stats;
pub mod tee;
pub mod translate;
pub mod usage;
pub mod warmer;
