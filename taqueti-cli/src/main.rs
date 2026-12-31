mod logging;

use std::path::PathBuf;

use anyhow::Context;

fn main() -> anyhow::Result<()> {
    let _log_guard = logging::init(&default_log_dir()?)?;

    tracing::info!(
        identifier = taqueti_core::APP_IDENTIFIER,
        version = taqueti_core::VERSION,
        "taqueti-cli starting"
    );

    Ok(())
}

/// Headless binaries share the Tauri shell's XDG data location, so both write
/// logs into `<data dir>/dev.taqueti/logs`.
fn default_log_dir() -> anyhow::Result<PathBuf> {
    let data_dir = match std::env::var_os("XDG_DATA_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME").context("HOME is not set")?;
            PathBuf::from(home).join(".local/share")
        }
    };
    Ok(data_dir.join(taqueti_core::APP_IDENTIFIER).join("logs"))
}
