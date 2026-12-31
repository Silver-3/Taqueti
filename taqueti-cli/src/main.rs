mod logging;

fn main() -> anyhow::Result<()> {
    let paths = taqueti_core::paths::Paths::from_env()?;
    let config = taqueti_core::config::Config::ensure_file(&paths.config_file())?;
    let _log_guard = logging::init(&paths.logs_dir(&config.profile), &config.logging.level)?;
    let storage = taqueti_core::storage::Storage::init(config, &paths)?;

    tracing::info!(
        identifier = taqueti_core::APP_IDENTIFIER,
        version = taqueti_core::VERSION,
        profile = %storage.config().profile,
        "taqueti-cli starting"
    );

    Ok(())
}
