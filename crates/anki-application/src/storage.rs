//! SQLite configuration and embedded core migrations.
use std::{path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use sqlx::{
    SqlSafeStr, SqlitePool,
    migrate::{Migration, MigrationType, Migrator},
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

const MIGRATIONS: &[(i64, &str, &str)] = include!(concat!(env!("OUT_DIR"), "/migrations.rs"));
pub const CORE_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

fn supported(version: &str) -> bool {
    let mut parts = version.split('.');
    let mut triple = [0u32; 3];
    for component in &mut triple {
        let Some(value) = parts.next().and_then(|v| v.parse().ok()) else {
            return false;
        };
        *component = value;
    }
    triple >= [3, 51, 3]
}

pub(super) async fn open(path: &Path) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10))
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Full);
    let pool = SqlitePoolOptions::new()
        .max_connections(6)
        .acquire_timeout(Duration::from_secs(15))
        .connect_with(options)
        .await
        .context("cannot open SQLite database")?;
    let version: String = sqlx::query_scalar("SELECT sqlite_version()")
        .fetch_one(&pool)
        .await?;
    ensure!(
        supported(&version),
        "SQLite >= 3.51.3 is required, found {version}"
    );
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await?;
    ensure!(mode == "wal", "database requires WAL journal mode");
    let migrations = MIGRATIONS
        .iter()
        .map(|&(version, name, sql)| {
            Migration::new(
                version,
                name.into(),
                MigrationType::Simple,
                sql.into_sql_str(),
                false,
            )
        })
        .collect::<Vec<_>>();
    Migrator::with_migrations(migrations)
        .run(&pool)
        .await
        .context("cannot migrate core database")?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_gate_is_numeric() {
        for version in ["3.51.2", "3.9.9", "3.51", "bad"] {
            assert!(!super::supported(version));
        }
        for version in ["3.51.3", "3.51.10", "3.52.0", "4.0.0"] {
            assert!(super::supported(version));
        }
    }
}
