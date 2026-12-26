pub mod audit;
pub mod clients;

pub mod config;

pub mod database;
pub mod execution;
pub mod files;
pub mod gpu;
pub mod id;

pub mod exec_sessions;

pub mod error;
pub mod mcp;

pub mod migration;
pub mod model;
pub mod operation;

pub mod security;
pub mod ssh;

pub mod state;

pub mod terminal;
pub mod transfer;

pub mod tunnels;

#[cfg(feature = "desktop")]
mod desktop;
#[cfg(feature = "desktop")]
pub use desktop::run;
