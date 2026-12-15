//! Plinx: a small desktop browser for Plaud recordings, built on the `plaud` CLI.

pub mod acp;
pub mod app;
pub mod config;
pub mod library;
pub mod plaud;
pub mod prompts;

pub use app::PlinxApp;
pub use plaud::CliBackend;
