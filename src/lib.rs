//! Plinx: a small desktop browser for Plaud recordings, built on the `plaud` CLI.

pub mod app;
pub mod config;
pub mod library;
pub mod plaud;

pub use app::PlinxApp;
pub use plaud::CliBackend;
