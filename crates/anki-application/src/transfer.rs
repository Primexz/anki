//! Validate a portable archive in a private database, then publish it atomically.
use super::*;
use sqlx::{Connection, sqlite::SqliteConnectOptions};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Serialize)]
pub struct ImportResult {
    pub imported: usize,
    pub projects: usize,
    pub relations: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportRequest {
    version: Option<String>,
    #[serde(default)]
    projects: Vec<Project>,
    memories: Vec<Value>,
    #[serde(default)]
    relations: Vec<Link>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    id: String,
    name: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    source: String,
    target: String,
    relation: String,
}

fn mapped<'a>(ids: &'a HashMap<String, String>, id: &str) -> Result<&'a str> {
    ids.get(id)
        .map(String::as_str)
        .ok_or_else(|| invalid("Unknown reference in import"))
}

async fn stage(db: &mut Db, actor: &str, archive: ImportRequest) -> Result<()> {
    let mut projects = HashMap::new();
    for p in archive.projects {
        let name = anki_domain::label(&p.name, 128)?;
        let id = create_project(db, actor, &name).await?;
        if projects.insert(p.id, id).is_some() {
            return Err(invalid("Duplicate project id"));
        }
    }
    let mut memories = HashMap::new();
    let mut archived = Vec::new();
    let mut superseded = HashSet::new();
    for mut item in archive.memories {
        let fields = item
            .as_object_mut()
            .ok_or_else(|| invalid("Expected memory object"))?;
        let original = fields.remove("id");
        let status = fields.remove("status").unwrap_or(json!("active"));
        for k in [
            "revision",
            "created_at",
            "updated_at",
            "created_by",
            "updated_by",
        ] {
            fields.remove(k);
        }
        if let Some(v) = fields.get_mut("project_id")
            && !v.is_null()
        {
            *v = json!(mapped(
                &projects,
                v.as_str().ok_or_else(|| invalid("Invalid project id"))?
            )?);
        }
        // A portable archive never carries live retry receipts.
        fields.remove("idempotency_key");
        dispatch::validate(&item)?;
        let id = memory::insert(db, actor, memory::creation(item)?).await?.id;
        if let Some(v) = original {
            let key = v.as_str().ok_or_else(|| invalid("Invalid memory id"))?;
            if memories.insert(key.to_owned(), id.clone()).is_some() {
                return Err(invalid("Duplicate memory id"));
            }
        }
        match status.as_str() {
            Some("archived") => archived.push(id),
            Some("superseded") => {
                superseded.insert(id);
            }
            Some("active") => {}
            _ => return Err(invalid("Invalid memory status")),
        }
    }
    for link in archive.relations {
        let source = mapped(&memories, &link.source)?;
        let target = mapped(&memories, &link.target)?;
        let mut edge = graph::Change {
            source: source.to_owned(),
            target: target.to_owned(),
            relation: decode(Value::String(link.relation))?,
            source_revision: None,
            target_revision: None,
        };
        if edge.relation == anki_domain::Relation::Supersedes {
            superseded.remove(target);
            // Earlier supersessions in this import may have changed either revision.
            let (sr, tr): (i64, i64) = sqlx::query_as(
                "SELECT s.revision,t.revision FROM memories s,memories t WHERE s.id=? AND t.id=?",
            )
            .bind(source)
            .bind(target)
            .fetch_one(&mut *db)
            .await?;
            edge.source_revision = Some(sr);
            edge.target_revision = Some(tr);
        }
        graph::apply(db, actor, graph::LinkAction::Add, edge).await?;
    }
    // Merged sources have no superseding edge. Preserve their content outside
    // active recall, since portable archives do not include merge receipts.
    for id in archived.into_iter().chain(superseded) {
        let edit = memory::Edit::archive(db, &id, 1).await?;
        memory::apply(db, actor, edit).await?;
    }
    Ok(())
}

impl Service {
    pub async fn import(&self, actor: &str, archive: ImportRequest) -> Result<ImportResult> {
        dispatch::authorize(actor, true)?;
        if archive.version.as_deref().is_some_and(|v| v != "1.0") {
            return Err(invalid("Unsupported export version"));
        }
        // Fail fast during a rebuild, but never block one while staging.
        drop(self.writes.admit()?);
        let counts = ImportResult {
            imported: archive.memories.len(),
            projects: archive.projects.len(),
            relations: archive.relations.len(),
        };
        let temp = tempfile::Builder::new()
            .prefix(".import-")
            .tempdir_in(
                self.db_path
                    .parent()
                    .ok_or_else(|| invalid("Invalid path"))?,
            )
            .map_err(|_| internal())?;
        let path = temp.path().join("stage.db");
        let staging = Self::open(path.clone()).await?;
        let mut tx = staging.pool.begin_with("BEGIN IMMEDIATE").await?;
        let staged = stage(&mut tx, actor, archive).await;
        if staged.is_ok() {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        staging.pool.close().await;
        staged?;

        self.publish(&path).await?;
        Ok(counts)
    }

    async fn publish(&self, path: &Path) -> Result<()> {
        // Recheck after staging. Never return an attached connection to the
        // live pool, including when a cancelled future drops its transaction.
        let _permit = self.writes.enter().await?;
        let options = SqliteConnectOptions::new()
            .filename(self.db_path.as_ref())
            .foreign_keys(true);
        let mut db = Db::connect_with(&options).await?;
        sqlx::query("ATTACH DATABASE ? AS incoming")
            .bind(path.to_str().ok_or_else(|| invalid("Invalid path"))?)
            .execute(&mut db)
            .await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        if sqlx::query(
            "SELECT 1 FROM incoming.projects i JOIN main.projects p ON p.name=i.name LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
        {
            return Err(conflict("An imported project name already exists"));
        }
        sqlx::raw_sql("INSERT INTO main.projects SELECT * FROM incoming.projects;
        INSERT INTO main.memories SELECT * FROM incoming.memories;
        UPDATE main.memories SET graph_version=0 WHERE id IN (SELECT id FROM incoming.memories);
        INSERT INTO main.memory_revisions SELECT * FROM incoming.memory_revisions;
        INSERT INTO main.memory_tags SELECT * FROM incoming.memory_tags;
        INSERT INTO main.memory_references SELECT * FROM incoming.memory_references;
        INSERT INTO main.memory_sections SELECT * FROM incoming.memory_sections;
        INSERT INTO main.relations SELECT * FROM incoming.relations;
        INSERT INTO main.activity(id,actor,operation,resource_id,revision,created_at,details)
        SELECT id,actor,operation,resource_id,revision,created_at,details FROM incoming.activity ORDER BY seq;")
        .execute(&mut *tx).await?;
        let current: Vec<Json<Value>> = sqlx::query_scalar(
            "SELECT snapshot FROM incoming.memory_revisions r
             JOIN incoming.memories m ON m.id=r.memory_id AND m.revision=r.revision",
        )
        .fetch_all(&mut *tx)
        .await?;
        for Json(memory) in current {
            anki_retrieval::index(&mut tx, &memory)
                .await
                .map_err(|_| internal())?;
        }
        tx.commit().await?;
        // Publication is final. A cleanup error must not invite a second import.
        let _ = db.close().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive() -> ImportRequest {
        serde_json::from_value(json!({
            "projects":[{"id":"p","name":"Example"}],
            "memories":[{"title":"Test","content":"Synthetic example","project_id":"p"}]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn owner_and_reindex_checks_cover_both_sides_of_staging() -> Result<()> {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("live.db")).await?;
        let exclusive = service.writes.admission.write().await;
        let denied = service.import("agent:test", archive()).await.unwrap_err();
        assert_eq!(denied.status, 403);
        // An invalid memory would fail if staging ran before admission.
        let mut invalid = archive();
        invalid.memories.push(Value::Null);
        let busy = service.import("owner", invalid).await.unwrap_err();
        assert_eq!((busy.status, busy.code.as_str()), (503, "reindexing"));
        // Simulate a rebuild starting after staging. No attachment may open.
        let missing = home.path().join("missing.db");
        let busy = service.publish(&missing).await.unwrap_err();
        assert_eq!((busy.status, busy.code.as_str()), (503, "reindexing"));
        assert!(!missing.exists());
        drop(exclusive);
        assert_eq!(service.import("owner", archive()).await?.imported, 1);
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_queued_publication_releases_reindex_admission() -> Result<()> {
        use std::task::{Context, Waker};

        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("live.db")).await?;
        let _writer = service.writes.serial.lock().await;
        let path = home.path().join("stage.db");
        let mut queued = Box::pin(service.publish(&path));
        assert!(
            queued
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(service.writes.admission.try_write().is_err());
        drop(queued);
        assert!(service.writes.admission.try_write().is_ok());
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn publication_failure_rolls_back_and_releases_the_writer() -> Result<()> {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("live.db")).await?;
        sqlx::query(
            "CREATE TRIGGER reject_import BEFORE INSERT ON activity
                     BEGIN SELECT RAISE(ABORT,'test failure'); END",
        )
        .execute(service.pool())
        .await?;
        assert!(service.import("owner", archive()).await.is_err());
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM projects), (SELECT count(*) FROM memories),
                    (SELECT count(*) FROM memory_revisions)",
        )
        .fetch_one(service.pool())
        .await?;
        assert_eq!(counts, (0, 0, 0));
        sqlx::query("DROP TRIGGER reject_import")
            .execute(service.pool())
            .await?;
        assert_eq!(service.import("owner", archive()).await?.projects, 1);
        assert!(!home.path().read_dir().unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".import-")
        }));
        Ok(())
    }
}
