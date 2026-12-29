//! Shaderglaze: real-time shader effects for Linux desktops.

mod above;
mod appimage;
mod between;
mod builtin;
mod cli;
mod download;
mod engine;
mod game;
mod hdr;
mod hotkeys;
mod overlay;
mod parts;
mod profile;
mod settings;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser as _;
use glaze_shader::Library;
use tracing_subscriber::EnvFilter;

pub const APP_ID: &str = "io.github.shaderglaze.Shaderglaze";

fn main() -> ExitCode {
    // SAFETY: this is the only thread so far.
    unsafe { appimage::prepare() };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let cli = cli::Cli::parse();
    if let Some(cli::Task::Between { command }) = &cli.command {
        return between::run(command).unwrap_or_else(|error| {
            eprintln!("shaderglaze: {error:#}");
            ExitCode::FAILURE
        });
    }
    let settings = settings::Settings::load();
    let Some(task) = cli.command else {
        return ui::run(cli.window, settings);
    };
    match cli::run(task, &scan_library(&settings.shader_folders)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("shaderglaze: {error:#}");
            ExitCode::FAILURE
        }
    }
}

/// Finds all shaders: built in, downloaded, installed and in `folders`.
pub fn scan_library(folders: &[PathBuf]) -> Library {
    let mut roots = Vec::new();
    match builtin::install_shaders() {
        Ok(root) => roots.push(root),
        Err(error) => tracing::warn!("the built-in shaders are not available: {error:#}"),
    }
    roots.extend_from_slice(folders);
    roots.extend(download::folder());
    roots.extend(glaze_shader::default_roots());
    Library::scan(&roots)
}
