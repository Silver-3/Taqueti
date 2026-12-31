//! Taqueti-owned SQLite database with versioned schema migrations.
//!
//! The SDK manages its own store databases; this one holds app-level
//! tables (app metadata today, settings and drafts in later phases) and
//! keeps them in step with the app version.

use std::path::{Path, PathBuf};

use rusqlite::Connection;
use thiserror::Error;

/// One schema upgrade, applied exactly once, in version order, each inside
/// its own transaction.
///
/// Migrations are immutable once shipped: never edit a released entry, fix
/// forward with a new one. Prefer additive changes (new tables, nullable
/// columns, no renames) and keep them fast — migrations run at startup and
/// block the app.
pub struct Migration {
    pub version: i64,
    pub description: &'static str,
    pub sql: &'static str,
}

/// The complete migration history, ascending by version.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    description: "app_meta key-value table",
    sql: "\
        CREATE TABLE app_meta (
            key        TEXT PRIMARY KEY NOT NULL,
            value      TEXT NOT NULL,
            updated_at TEXT NOT NULL DEFAULT (datetime('now'))
        )",
}];

/// The schema version this build expects.
pub fn schema_version() -> i64 {
    MIGRATIONS.last().map_or(0, |migration| migration.version)
}

/// Open the app database at `path` — creating parent directories and the
/// file as needed — and bring its schema up to date.
pub fn open(path: &Path) -> Result<Connection, DbError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| DbError::CreateDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let conn = Connection::open(path).map_err(|source| DbError::Open {
        path: path.to_path_buf(),
        source,
    })?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    migrate(&conn)?;
    Ok(conn)
}

/// Apply every migration newer than the database's current version and
/// return the version it ended at.
pub fn migrate(conn: &Connection) -> Result<i64, DbError> {
    migrate_with(conn, MIGRATIONS)
}

/// [`migrate`] against an explicit history — tests use this to exercise
/// upgrade paths and failure behaviour without touching the shipped list.
pub fn migrate_with(conn: &Connection, migrations: &[Migration]) -> Result<i64, DbError> {
    let current = current_version(conn)?;
    let supported = migrations.last().map_or(0, |migration| migration.version);
    if current > supported {
        return Err(DbError::SchemaTooNew {
            found: current,
            supported,
        });
    }

    for migration in migrations
        .iter()
        .filter(|migration| migration.version > current)
    {
        tracing::info!(
            version = migration.version,
            description = migration.description,
            "applying database migration"
        );
        let tx = conn
            .unchecked_transaction()
            .map_err(|source| DbError::Migrate {
                version: migration.version,
                source,
            })?;
        conn.execute_batch(migration.sql)
            .map_err(|source| DbError::Migrate {
                version: migration.version,
                source,
            })?;
        conn.pragma_update(None, "user_version", migration.version)
            .map_err(|source| DbError::Migrate {
                version: migration.version,
                source,
            })?;
        tx.commit().map_err(|source| DbError::Migrate {
            version: migration.version,
            source,
        })?;
    }

    Ok(supported.max(current))
}

fn current_version(conn: &Connection) -> Result<i64, DbError> {
    Ok(conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?)
}

#[derive(Debug, Error)]
pub enum DbError {
    #[error("creating app database directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("opening app database {path}: {source}")]
    Open {
        path: PathBuf,
        source: rusqlite::Error,
    },
    #[error("applying migration {version}: {source}")]
    Migrate {
        version: i64,
        source: rusqlite::Error,
    },
    #[error(
        "app database is at schema version {found}, but this build only knows up to {supported} — upgrade Taqueti"
    )]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("database query failed: {0}")]
    Query(#[from] rusqlite::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested_db_path(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("nested").join("taqueti.db")
    }

    #[test]
    fn fresh_database_is_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let path = nested_db_path(&dir);
        let conn = open(&path).unwrap();

        assert_eq!(current_version(&conn).unwrap(), schema_version());
        conn.execute("INSERT INTO app_meta (key, value) VALUES ('k', 'v')", [])
            .unwrap();
        let value: String = conn
            .query_one("SELECT value FROM app_meta WHERE key = 'k'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(value, "v");
    }

    #[test]
    fn migration_runs_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = nested_db_path(&dir);

        let conn = open(&path).unwrap();
        conn.execute("INSERT INTO app_meta (key, value) VALUES ('k', 'v')", [])
            .unwrap();
        drop(conn);

        // Reopening against the populated database changes nothing.
        let conn = open(&path).unwrap();
        assert_eq!(current_version(&conn).unwrap(), schema_version());
        let count: i64 = conn
            .query_one("SELECT COUNT(*) FROM app_meta", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn database_from_a_newer_build_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("taqueti.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", schema_version() + 1)
            .unwrap();
        drop(conn);

        assert!(matches!(open(&path), Err(DbError::SchemaTooNew { .. })));
    }

    #[test]
    fn failed_migration_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.db");
        let conn = Connection::open(&path).unwrap();
        let migrations = [
            Migration {
                version: 1,
                description: "ok",
                sql: "CREATE TABLE t (x INTEGER)",
            },
            Migration {
                version: 2,
                description: "broken",
                sql: "CREATE TABLE u (x INTEGER); SELECT FROM",
            },
        ];

        assert!(migrate_with(&conn, &migrations).is_err());

        // The broken migration left no trace: version and table u are
        // untouched, table t (committed earlier) remains.
        assert_eq!(current_version(&conn).unwrap(), 1);
        let u_exists: i64 = conn
            .query_one(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'u'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(u_exists, 0);
    }

    #[test]
    fn upgrade_path_from_an_older_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = nested_db_path(&dir);

        // A database left at version 1 by an older build, with data in it.
        let conn = open(&path).unwrap();
        conn.execute("INSERT INTO app_meta (key, value) VALUES ('k', 'v')", [])
            .unwrap();
        let old_version = current_version(&conn).unwrap();
        drop(conn);

        // Simulate the next release shipping migration 2 on top: the
        // shipped history is untouched, so exercise the mechanism directly.
        let conn = Connection::open(&path).unwrap();
        let future = [Migration {
            version: old_version + 1,
            description: "hypothetical future migration",
            sql: "CREATE TABLE future_t (x INTEGER)",
        }];
        assert_eq!(migrate_with(&conn, &future).unwrap(), old_version + 1);
        let rows: i64 = conn
            .query_one("SELECT COUNT(*) FROM app_meta", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1, "existing data must survive an upgrade");
    }
}
