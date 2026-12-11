//! FREELOADER: a local-first development companion.
//!
//! The library holds all logic; `main.rs` is a thin wrapper around [`cli::run`].
#![forbid(unsafe_code)]

pub mod capture;
pub mod checkpoint;
pub mod cli;
pub mod config;
pub mod db;
pub mod discover;
pub mod error;
pub mod exclude;
pub mod git;
pub mod gitignore;
pub mod init;
pub mod project;
pub mod render;
pub mod resume;
pub mod state;

pub use error::{Error, Result};
