//! Filesystem layout: the config file and the per-profile data directories.
//!
//! Everything Taqueti writes lives under two roots resolved from the XDG
//! base directories, so the Tauri shell and the CLI always agree on where
//! files are.

use std::path::PathBuf;

use thiserror::Error;

use crate::APP_IDENTIFIER;

/// Filesystem roots Taqueti keeps its files under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    config_root: PathBuf,
    data_root: PathBuf,
}

impl Paths {
    /// Resolve from `XDG_CONFIG_HOME` / `XDG_DATA_HOME`, falling back to
    /// `$HOME/.config` and `$HOME/.local/share`.
    pub fn from_env() -> Result<Self, PathsError> {
        let home = home_dir()?;
        let config_root = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let data_root = std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        Ok(Self::new(config_root, data_root))
    }

    /// Build paths from explicit roots (tests, custom installs).
    pub fn new(config_root: impl Into<PathBuf>, data_root: impl Into<PathBuf>) -> Self {
        Self {
            config_root: config_root.into(),
            data_root: data_root.into(),
        }
    }

    /// The single config file shared by all profiles.
    pub fn config_file(&self) -> PathBuf {
        self.config_root.join(APP_IDENTIFIER).join("config.toml")
    }

    /// Shared app-data directory (`<data root>/dev.taqueti`).
    pub fn app_data_dir(&self) -> PathBuf {
        self.data_root.join(APP_IDENTIFIER)
    }

    /// Everything one profile owns: logs, app database, media cache, SDK
    /// store. Deleting the directory wipes the profile completely.
    pub fn profile_dir(&self, profile: &str) -> PathBuf {
        self.app_data_dir().join("profiles").join(profile)
    }

    /// Daily-rotating log files.
    pub fn logs_dir(&self, profile: &str) -> PathBuf {
        self.profile_dir(profile).join("logs")
    }

    /// Taqueti-owned SQLite database (app metadata today, settings and
    /// drafts in later phases).
    pub fn app_db_path(&self, profile: &str) -> PathBuf {
        self.profile_dir(profile).join("taqueti.db")
    }

    /// Size-capped cache for media files the app writes (downloads,
    /// thumbnails, uploads in flight).
    pub fn media_cache_dir(&self, profile: &str) -> PathBuf {
        self.profile_dir(profile).join("media-cache")
    }

    /// The SDK's native SQLite store: state, event cache, media, crypto.
    pub fn sdk_store_dir(&self, profile: &str) -> PathBuf {
        self.profile_dir(profile).join("sdk")
    }
}

fn home_dir() -> Result<PathBuf, PathsError> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .ok_or(PathsError::HomeNotSet)
}

#[derive(Debug, Error)]
pub enum PathsError {
    #[error("HOME is not set; cannot resolve config/data directories")]
    HomeNotSet,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn profile_layout_is_stable() {
        let paths = Paths::new("/tmp/cfg", "/tmp/data");
        assert_eq!(
            paths.config_file(),
            Path::new("/tmp/cfg/dev.taqueti/config.toml")
        );
        assert_eq!(paths.app_data_dir(), Path::new("/tmp/data/dev.taqueti"));
        assert_eq!(
            paths.profile_dir("default"),
            Path::new("/tmp/data/dev.taqueti/profiles/default")
        );
        assert_eq!(
            paths.logs_dir("default"),
            Path::new("/tmp/data/dev.taqueti/profiles/default/logs")
        );
        assert_eq!(
            paths.app_db_path("work"),
            Path::new("/tmp/data/dev.taqueti/profiles/work/taqueti.db")
        );
        assert_eq!(
            paths.media_cache_dir("work"),
            Path::new("/tmp/data/dev.taqueti/profiles/work/media-cache")
        );
        assert_eq!(
            paths.sdk_store_dir("work"),
            Path::new("/tmp/data/dev.taqueti/profiles/work/sdk")
        );
    }

    #[test]
    fn from_env_resolves_under_the_app_identifier() {
        let paths = Paths::from_env().expect("HOME is set in test environments");
        assert!(paths.app_data_dir().ends_with(APP_IDENTIFIER));
        assert!(paths.config_file().ends_with("dev.taqueti/config.toml"));
    }
}
