//! Windows daemon for the Statime Precision Time Protocol library.
//!
//! This crate only contains code on windows targets. On other platforms it is
//! empty, and the binaries only print an error.
#![cfg(windows)]

pub mod clock;
pub mod config;
pub mod daemon;
pub mod interface;
pub mod metrics;
pub mod observer;
pub mod socket;
pub mod tlvforwarder;
pub mod tracing;

use std::path::{Path, PathBuf};

use config::Config;
pub use metrics::exporter::main as metrics_exporter_main;
use tracing::LogLevel;
use tracing_log::LogTracer;
use tracing_subscriber::util::SubscriberInitExt;

/// The location of the configuration file when none is given on the command
/// line: `%ProgramData%\statime\statime.toml`
pub fn default_config_path() -> PathBuf {
    let mut path = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    path.push("statime");
    path.push("statime.toml");
    path
}

pub fn initialize_logging_parse_config(path: &Path) -> Config {
    LogTracer::init().expect("Internal error: could not attach logger");

    // Early setup for logging
    let startup_tracing = crate::tracing::tracing_init(LogLevel::default());

    let config = ::tracing::subscriber::with_default(startup_tracing, || {
        Config::from_file(path).unwrap_or_else(|e| {
            eprintln!("{}: {e}", path.display());
            std::process::exit(1);
        })
    });

    crate::tracing::tracing_init(config.loglevel).init();
    config
}
