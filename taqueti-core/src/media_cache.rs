//! Size-capped media cache directory with least-recently-used eviction.
//!
//! The SDK keeps its own media metadata store; this directory holds the
//! files Taqueti writes for the UI (downloads, thumbnails, uploads in
//! flight). [`MediaCache::trim`] removes the least recently modified files
//! until the cache fits under its cap.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use thiserror::Error;

/// What a [`MediaCache::trim`] pass removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrimReport {
    pub deleted_files: usize,
    pub freed_bytes: u64,
}

impl TrimReport {
    const NOTHING: Self = Self {
        deleted_files: 0,
        freed_bytes: 0,
    };
}

#[derive(Debug, Error)]
pub enum MediaCacheError {
    #[error("scanning media cache directory {path}: {source}")]
    Scan {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("reading metadata for {path}: {source}")]
    Metadata {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("deleting media cache file {path}: {source}")]
    Delete {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// App-managed cache directory with a hard size cap.
#[derive(Debug, Clone)]
pub struct MediaCache {
    dir: PathBuf,
    max_bytes: u64,
}

impl MediaCache {
    /// Cache rooted at `dir` whose total file size never exceeds `max_bytes`
    /// after a [`MediaCache::trim`] pass. A cap of `0` empties the cache.
    pub fn new(dir: impl Into<PathBuf>, max_bytes: u64) -> Self {
        Self {
            dir: dir.into(),
            max_bytes,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    /// Total size of the cached files, in bytes.
    pub fn total_size(&self) -> Result<u64, MediaCacheError> {
        Ok(self.collect_files()?.iter().map(|(_, size, _)| *size).sum())
    }

    /// Delete the least recently modified files until the cache fits under
    /// the cap. Files modified at the same instant go by path, so eviction
    /// is deterministic. Returns what was removed.
    pub fn trim(&self) -> Result<TrimReport, MediaCacheError> {
        let mut files = self.collect_files()?;
        let total: u64 = files.iter().map(|(_, size, _)| *size).sum();
        if total <= self.max_bytes {
            return Ok(TrimReport::NOTHING);
        }

        files.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));

        let mut remaining = total;
        let mut report = TrimReport::NOTHING;
        for (path, size, _) in files {
            if remaining <= self.max_bytes {
                break;
            }
            fs::remove_file(&path).map_err(|source| MediaCacheError::Delete { path, source })?;
            remaining = remaining.saturating_sub(size);
            report.deleted_files += 1;
            report.freed_bytes += size;
        }
        Ok(report)
    }

    /// Every file below `dir`, recursively; symlinks are left alone.
    fn collect_files(&self) -> Result<Vec<(PathBuf, u64, SystemTime)>, MediaCacheError> {
        let mut files = Vec::new();
        let mut dirs = vec![self.dir.clone()];
        while let Some(dir) = dirs.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(MediaCacheError::Scan { path: dir, source });
                }
            };
            for entry in entries {
                let entry = entry.map_err(|source| MediaCacheError::Scan {
                    path: dir.clone(),
                    source,
                })?;
                let path = entry.path();
                let file_type = entry
                    .file_type()
                    .map_err(|source| MediaCacheError::Metadata {
                        path: path.clone(),
                        source,
                    })?;
                if file_type.is_dir() {
                    dirs.push(path);
                } else if file_type.is_file() {
                    let metadata =
                        fs::metadata(&path).map_err(|source| MediaCacheError::Metadata {
                            path: path.clone(),
                            source,
                        })?;
                    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    files.push((path, metadata.len(), modified));
                }
            }
        }
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    /// Write a file of `size` bytes with a deterministic modification time.
    fn cached_file(dir: &Path, name: &str, size: usize, age_seconds: u64) {
        let path = dir.join(name);
        fs::write(&path, vec![0u8; size]).unwrap();
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000 - age_seconds);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn under_cap_keeps_everything() {
        let dir = tempfile::tempdir().unwrap();
        cached_file(dir.path(), "a.bin", 100, 10);
        cached_file(dir.path(), "b.bin", 100, 5);

        let cache = MediaCache::new(dir.path(), 500);
        assert_eq!(cache.trim().unwrap(), TrimReport::NOTHING);
        assert_eq!(cache.total_size().unwrap(), 200);
        assert!(dir.path().join("a.bin").exists());
        assert!(dir.path().join("b.bin").exists());
    }

    #[test]
    fn over_cap_evicts_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        cached_file(dir.path(), "old-1.bin", 100, 30);
        cached_file(dir.path(), "old-2.bin", 100, 20);
        cached_file(dir.path(), "new-1.bin", 100, 10);
        cached_file(dir.path(), "new-2.bin", 100, 5);

        let cache = MediaCache::new(dir.path(), 250);
        let report = cache.trim().unwrap();

        // 400 bytes total, cap 250: the two oldest files (200 bytes) go.
        assert_eq!(report.deleted_files, 2);
        assert_eq!(report.freed_bytes, 200);
        assert!(!dir.path().join("old-1.bin").exists());
        assert!(!dir.path().join("old-2.bin").exists());
        assert!(dir.path().join("new-1.bin").exists());
        assert!(dir.path().join("new-2.bin").exists());
        assert_eq!(cache.total_size().unwrap(), 200);
    }

    #[test]
    fn zero_cap_empties_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        cached_file(dir.path(), "a.bin", 10, 10);
        cached_file(dir.path(), "b.bin", 10, 5);

        let cache = MediaCache::new(dir.path(), 0);
        let report = cache.trim().unwrap();
        assert_eq!(report.deleted_files, 2);
        assert_eq!(report.freed_bytes, 20);
        assert_eq!(cache.total_size().unwrap(), 0);
    }

    #[test]
    fn missing_directory_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let cache = MediaCache::new(dir.path().join("not-created"), 100);
        assert_eq!(cache.trim().unwrap(), TrimReport::NOTHING);
        assert_eq!(cache.total_size().unwrap(), 0);
    }

    #[test]
    fn nested_files_count_towards_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("sub").join("deeper");
        fs::create_dir_all(&nested).unwrap();
        cached_file(dir.path(), "top.bin", 100, 10);
        cached_file(&nested, "deep.bin", 100, 5);

        let cache = MediaCache::new(dir.path(), 150);
        let report = cache.trim().unwrap();
        assert_eq!(report.deleted_files, 1);
        assert!(!dir.path().join("top.bin").exists());
        assert!(nested.join("deep.bin").exists());
    }

    #[test]
    fn symlinks_are_never_deleted() {
        let dir = tempfile::tempdir().unwrap();
        cached_file(dir.path(), "real.bin", 100, 10);
        std::os::unix::fs::symlink(dir.path().join("real.bin"), dir.path().join("link.bin"))
            .unwrap();

        let cache = MediaCache::new(dir.path(), 0);
        let report = cache.trim().unwrap();
        assert_eq!(report.deleted_files, 1, "only the regular file goes");
        assert!(!dir.path().join("real.bin").exists());
        assert!(dir.path().join("link.bin").symlink_metadata().is_ok());
    }
}
