//! Transport-independent API. A command and all its projections share a transaction.
mod automation;
mod capture;
mod command;
mod dispatch;
mod error;
mod graph;
mod maintenance;
mod memory;
mod projects;
mod read;
mod review;
mod storage;
mod transfer;

use anki_domain::{MAX_TOKEN_BUDGET, Memory, Status, new_id, now};
pub use capture::parse_capture_json;
pub use dispatch::{Mutation, Operation, QueryKind};
pub use error::AppError;
use error::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection as Db, SqlitePool, types::Json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
pub use storage::CORE_VERSION;
use tokio::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard};
pub use transfer::{ImportRequest, ImportResult};
use uuid::Uuid;

// Activity is immutable. Scope the marker to polling this one write future,
// including nested saves and merge receipts, even on cancellation or error.
tokio::task_local! { static AUTOMATIC: (); }

#[derive(Default)]
struct Writes {
    serial: Mutex<()>,
    admission: RwLock<()>,
    reindex: Mutex<()>,
}

// Keep both guards until the transaction commits or rolls back. Tokio's
// FIFO admission lock also rejects readers while a rebuild waits its turn.
struct WritePermit<'a> {
    _serial: MutexGuard<'a, ()>,
    _admission: RwLockReadGuard<'a, ()>,
}

impl Writes {
    fn admit(&self) -> Result<RwLockReadGuard<'_, ()>> {
        self.admission.try_read().map_err(|_| reindexing())
    }

    async fn enter(&self) -> Result<WritePermit<'_>> {
        Ok(self.serialize(self.admit()?).await)
    }

    async fn serialize<'a>(&'a self, admission: RwLockReadGuard<'a, ()>) -> WritePermit<'a> {
        WritePermit {
            _admission: admission,
            _serial: self.serial.lock().await,
        }
    }
}

fn reindexing() -> AppError {
    AppError::new(
        503,
        "reindexing",
        "Search reindex in progress. Retry in a few seconds with the same request and idempotency key.",
    )
}
#[derive(Clone)]
pub struct Service {
    pool: SqlitePool,
    writes: Arc<Writes>,
    db_path: Arc<Path>,
}

impl Service {
    pub async fn open(db_path: PathBuf) -> Result<Self> {
        let pool = storage::open(&db_path)
            .await
            .map_err(|e| AppError::new(500, "database_open", &format!("{e:#}")))?;
        review::backfill(&pool).await?;
        anki_retrieval::init(&pool)
            .await
            .map_err(|e| AppError::new(500, "retrieval_init", &format!("{e:#}")))?;
        Ok(Self {
            pool,
            writes: Arc::default(),
            db_path: db_path.into(),
        })
    }
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    async fn begin_write(
        &self,
    ) -> Result<(WritePermit<'_>, sqlx::Transaction<'static, sqlx::Sqlite>)> {
        let permit = self.writes.enter().await?;
        // IMMEDIATE also serializes read/check/write sequences across processes.
        let tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        Ok((permit, tx))
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn decode<T: DeserializeOwned>(input: Value) -> Result<T> {
    serde_json::from_value(input).map_err(|_| invalid("Missing, invalid or unexpected field"))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ById {
    id: String,
}

async fn create_project(db: &mut Db, actor: &str, name: &str) -> Result<String> {
    let id = new_id("prj");
    sqlx::query("INSERT INTO projects(id,name,created_at,created_by) VALUES(?,?,?,?)")
        .bind(&id)
        .bind(name)
        .bind(now())
        .bind(actor)
        .execute(&mut *db)
        .await?;
    audit(db, actor, "projects.create", &id, None, json!({})).await?;
    Ok(id)
}

async fn audit(
    db: &mut Db,
    actor: &str,
    op: &str,
    id: &str,
    revision: Option<i64>,
    mut details: Value,
) -> Result<()> {
    // Capture scope at event time. Moving or purging a memory must not
    // accidentally expose its old activity in the shared feed.
    let projects: Vec<String> = if op.starts_with("projects.") {
        vec![id.to_owned()]
    } else {
        sqlx::query_scalar("SELECT DISTINCT project_id FROM memories WHERE id IN (?,?,?) AND project_id IS NOT NULL ORDER BY project_id")
            .bind(id).bind(details["source"].as_str()).bind(details["target"].as_str())
            .fetch_all(&mut *db).await?
    };
    details["projects"] = json!(projects);
    if AUTOMATIC.try_with(|_| ()).is_ok() {
        details["automatic"] = json!(true);
        if actor == "maintenance" {
            // Immutable activity must not retain generated text, including
            // provider explanations which could quote a later-purged note.
            details["reason"] = json!(match op {
                "memories.update" => "Revised a memory after reviewing related notes",
                "memories.archive" => "Archived an obsolete memory",
                "memories.supersession" => "Synchronized status with supersession links",
                "maintenance.merge" => "Combined overlapping memories",
                "relations.create" => "Linked related memories",
                "relations.delete" => "Removed an outdated link",
                _ => "Automatic memory review",
            });
        }
    }
    sqlx::query("INSERT INTO activity(id, actor, operation, resource_id, revision, created_at, details) VALUES (?,?,?,?,?,?,?)")
        .bind(new_id("evt")).bind(actor).bind(op).bind(id).bind(revision).bind(now()).bind(Json(details)).execute(db).await?;
    Ok(())
}
