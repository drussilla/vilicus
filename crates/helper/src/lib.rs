//! Vilicus helper: runs agent sessions in pseudo-consoles and serves them to viewers.

pub mod action_log;
pub mod autostart;
pub mod busy;
pub mod channel;
pub mod child_env;
mod chunk;
pub mod claude;
pub mod cli;
pub mod clock;
mod codex;
pub mod config;
mod controllers;
mod deliver;
pub mod desktop;
pub mod diagnostics;
pub mod direnv;
pub mod discovery;
mod feed;
mod folders;
pub mod hook;
pub mod host;
pub mod hosts;
pub mod hub;
pub mod icon;
pub mod instance;
pub mod join;
pub mod link;
pub mod links;
pub mod log;
pub mod network;
pub mod onboarding_test;
mod power;
pub mod projects;
mod relay;
pub mod server;
pub mod session;
pub mod shell;
pub mod signal;
mod telemetry;

#[doc(hidden)]
pub use telemetry::test_tracing;

mod terminal_file;
#[cfg(windows)]
pub mod tray;
#[cfg(unix)]
mod unix;
pub mod update;
pub mod watch;
pub mod web_gateway;
mod workspace;

pub use feed::check as check_entry;
pub use hub::{Hub, HubConfig};
pub use server::serve;
