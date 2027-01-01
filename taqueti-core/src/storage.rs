//! Startup storage bootstrap: profile directories, app database, media
//! cache. Both the Tauri shell and the CLI run this before doing anything
//! else with the profile.

use std::path::PathBuf;

use thiserror::Error;

use crate::config::Config;
use crate::db;
use crate::media_cache::MediaCache;
use crate::paths::Paths;

/// Resolved, ready-to-use storage for one profile.
#[derive(Debug)]
pub struct Storage {
    config: Config,
    paths: Paths,
}

impl Storage {
    /// Create the profile's directories, migrate the app database, and trim
    /// the media cache to its configured cap.
    pub fn init(config: Config, paths: &Paths) -> Result<Self, StorageError> {
        config.validate()?;

        let profile_dir = paths.profile_dir(&config.profile);
        std::fs::create_dir_all(&profile_dir).map_err(|source| StorageError::CreateDir {
            path: profile_dir.clone(),
            source,
        })?;
        std::fs::create_dir_all(paths.media_cache_dir(&config.profile)).map_err(|source| {
            StorageError::CreateDir {
                path: paths.media_cache_dir(&config.profile),
                source,
            }
        })?;

        // The connection is dropped after migrating: the file on disk is the
        // artifact, and later phases decide how to share a live handle.
        db::open(&paths.app_db_path(&config.profile)).map_err(StorageError::Db)?;
        tracing::info!(
            path = %paths.app_db_path(&config.profile).display(),
            schema_version = db::schema_version(),
            "app database ready"
        );

        let storage = Self {
            config,
            paths: paths.clone(),
        };
        let report = storage.media_cache().trim()?;
        if report.deleted_files > 0 {
            tracing::info!(
                deleted_files = report.deleted_files,
                freed_bytes = report.freed_bytes,
                "media cache trimmed"
            );
        }

        Ok(storage)
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn profile_dir(&self) -> PathBuf {
        self.paths.profile_dir(&self.config.profile)
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.paths.logs_dir(&self.config.profile)
    }

    pub fn app_db_path(&self) -> PathBuf {
        self.paths.app_db_path(&self.config.profile)
    }

    pub fn media_cache_dir(&self) -> PathBuf {
        self.paths.media_cache_dir(&self.config.profile)
    }

    /// A handle to the profile's media cache. [`Storage::init`] has
    /// already trimmed it to the configured cap.
    pub fn media_cache(&self) -> MediaCache {
        MediaCache::new(
            self.paths.media_cache_dir(&self.config.profile),
            self.config
                .storage
                .media_cache_max_size_mib
                .saturating_mul(1024 * 1024),
        )
    }

    pub fn sdk_store_dir(&self) -> PathBuf {
        self.paths.sdk_store_dir(&self.config.profile)
    }
}

#[derive(Debug, Error)]
pub enum StorageError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Db(#[from] db::DbError),
    #[error(transparent)]
    MediaCache(#[from] crate::media_cache::MediaCacheError),
    #[error("creating directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn roots() -> (tempfile::TempDir, tempfile::TempDir) {
        (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap())
    }

    #[test]
    fn init_creates_directories_and_migrates_the_database() {
        let (config_root, data_root) = roots();
        let paths = Paths::new(config_root.path(), data_root.path());
        let config = Config::default();

        let storage = Storage::init(config, &paths).unwrap();

        assert!(storage.profile_dir().is_dir());
        assert!(storage.media_cache_dir().is_dir());
        assert!(storage.app_db_path().is_file());
        // The database came out of init migrated: reopening must be a no-op.
        let conn = db::open(&storage.app_db_path()).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, db::schema_version());
    }

    #[test]
    fn init_trims_the_media_cache_to_the_cap() {
        let (config_root, data_root) = roots();
        let paths = Paths::new(config_root.path(), data_root.path());
        let config = Config {
            storage: crate::config::StorageConfig {
                media_cache_max_size_mib: 0,
            },
            ..Config::default()
        };

        // Files from a previous run must not survive a zero-byte cap.
        let stale = data_root
            .path()
            .join("dev.taqueti/profiles/default/media-cache/stale.bin");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, b"data").unwrap();

        let storage = Storage::init(config, &paths).unwrap();
        assert!(!stale.exists());
        assert_eq!(storage.config().storage.media_cache_max_size_mib, 0);
    }

    #[test]
    fn init_rejects_an_invalid_profile() {
        let (config_root, data_root) = roots();
        let paths = Paths::new(config_root.path(), data_root.path());
        let config = Config {
            profile: "../escape".to_string(),
            ..Config::default()
        };

        assert!(matches!(
            Storage::init(config, &paths),
            Err(StorageError::Config(_))
        ));
        assert!(!data_root.path().join("dev.taqueti/profiles").exists());
    }
}
