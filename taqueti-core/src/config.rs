//! The TOML config file with sane defaults.
//!
//! One file (`<config root>/dev.taqueti/config.toml`) selects the profile
//! and tunes storage/logging. A missing file yields defaults; first run
//! writes the defaults out so users have something to edit.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Profile used when the config names none.
pub const DEFAULT_PROFILE: &str = "default";

/// Media cache cap in MiB when the config names none.
const DEFAULT_MEDIA_CACHE_MAX_SIZE_MIB: u64 = 512;

/// `tracing` filter when neither the config nor `RUST_LOG` names one.
const DEFAULT_LOG_LEVEL: &str = "info";

const FILE_HEADER: &str = "\
# Taqueti configuration. Unknown keys are rejected; see the Taqueti docs
# for the full schema.
";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Profile whose data directory holds everything this instance owns.
    #[serde(default = "default_profile")]
    pub profile: String,

    #[serde(default)]
    pub storage: StorageConfig,

    #[serde(default)]
    pub logging: LoggingConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profile: default_profile(),
            storage: StorageConfig::default(),
            logging: LoggingConfig::default(),
        }
    }
}

impl Config {
    /// Load from `path`; a missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let config: Self = toml::from_str(&raw).map_err(|source| ConfigError::Parse {
                    path: path.to_path_buf(),
                    source,
                })?;
                config.validate()?;
                Ok(config)
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_path_buf(),
                source,
            }),
        }
    }

    /// Load from `path`, writing the defaults there when the file is missing,
    /// so first run leaves an editable file behind.
    pub fn ensure_file(path: &Path) -> Result<Self, ConfigError> {
        let config = Self::load(path)?;
        if !path.exists() {
            config.save(path)?;
        }
        Ok(config)
    }

    /// Write the config as pretty TOML, creating parent directories.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let body = toml::to_string_pretty(self).map_err(|source| ConfigError::Serialize {
            path: path.to_path_buf(),
            source,
        })?;
        std::fs::write(path, format!("{FILE_HEADER}{body}")).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Reject values that would break the filesystem layout or confuse the
    /// user later.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !is_valid_profile_name(&self.profile) {
            return Err(ConfigError::InvalidProfile {
                name: self.profile.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Cap for the media cache directory in MiB. Startup eviction removes
    /// the least recently used files until the cache fits; `0` empties it.
    #[serde(default = "default_media_cache_max_size_mib")]
    pub media_cache_max_size_mib: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            media_cache_max_size_mib: DEFAULT_MEDIA_CACHE_MAX_SIZE_MIB,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingConfig {
    /// `tracing` filter used when `RUST_LOG` is unset.
    #[serde(default = "default_log_level")]
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: DEFAULT_LOG_LEVEL.to_string(),
        }
    }
}

fn default_profile() -> String {
    DEFAULT_PROFILE.to_string()
}

fn default_media_cache_max_size_mib() -> u64 {
    DEFAULT_MEDIA_CACHE_MAX_SIZE_MIB
}

fn default_log_level() -> String {
    DEFAULT_LOG_LEVEL.to_string()
}

/// Profile names become directory names, so they stay conservative:
/// 1–64 characters of ASCII letters, digits, `-` or `_`.
fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("reading config file {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing config file {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("writing config file {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("serializing config {path}: {source}")]
    Serialize {
        path: PathBuf,
        source: toml::ser::Error,
    },
    #[error(
        "invalid profile name {name:?}: use 1-64 characters of ASCII letters, digits, '-' or '_'"
    )]
    InvalidProfile { name: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let config = Config::default();
        assert_eq!(config.profile, "default");
        assert_eq!(config.storage.media_cache_max_size_mib, 512);
        assert_eq!(config.logging.level, "info");
        assert!(config.validate().is_ok());
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = Config::load(&path).unwrap();
        assert_eq!(config, Config::default());
        assert!(!path.exists(), "load must not create the file");
    }

    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        let config = Config {
            profile: "work".to_string(),
            storage: StorageConfig {
                media_cache_max_size_mib: 1024,
            },
            logging: LoggingConfig {
                level: "debug".to_string(),
            },
        };
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), config);
    }

    #[test]
    fn partial_file_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "profile = \"solo\"\n").unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.profile, "solo");
        assert_eq!(config.storage.media_cache_max_size_mib, 512);
        assert_eq!(config.logging.level, "info");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "profile = \"solo\"\nnonsense = true\n").unwrap();
        assert!(matches!(
            Config::load(&path),
            Err(ConfigError::Parse { .. })
        ));
    }

    #[test]
    fn invalid_profile_names_are_rejected() {
        let long_name = "a".repeat(65);
        for name in ["", "../escape", "has space", "emoji-🌮", long_name.as_str()] {
            let config = Config {
                profile: name.to_string(),
                ..Config::default()
            };
            assert!(config.validate().is_err(), "{name:?} should be invalid");
        }
        for name in ["default", "work-2", "profile_1", "a"] {
            let config = Config {
                profile: name.to_string(),
                ..Config::default()
            };
            assert!(config.validate().is_ok(), "{name:?} should be valid");
        }
    }

    #[test]
    fn ensure_file_writes_defaults_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let config = Config::ensure_file(&path).unwrap();
        assert_eq!(config, Config::default());
        assert!(path.exists());

        std::fs::write(&path, "profile = \"kept\"\n").unwrap();
        let config = Config::ensure_file(&path).unwrap();
        assert_eq!(config.profile, "kept");
    }
}
