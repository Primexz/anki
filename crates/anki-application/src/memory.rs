use super::*;
use anki_domain::{Importance, Kind, Reference};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Fields {
    pub(super) title: Option<String>,
    pub(super) summary: Option<String>,
    pub(super) content: Option<String>,
    pub(super) kind: Option<Kind>,
    pub(super) project_id: Option<String>,
    pub(super) shared: Option<bool>,
    pub(super) tags: Option<Vec<String>>,
    pub(super) references: Option<Vec<Reference>>,
    pub(super) importance: Option<Importance>,
}

fn fields(mut value: Value) -> Result<(Fields, bool)> {
    let obj = value
        .as_object_mut()
        .ok_or_else(|| invalid("Invalid fields"))?;
    if let Some(project) = obj.remove("project")
        && obj.insert("project_id".into(), project).is_some()
    {
        return Err(invalid("Duplicate project"));
    }
    if obj.is_empty() || obj.iter().any(|(k, v)| v.is_null() && k != "project_id") {
        return Err(invalid("Provide non-null memory fields"));
    }
    let explicit = obj.contains_key("project_id");
    let f: Fields = decode(value)?;
    if f.shared == Some(true) && f.project_id.is_some()
        || f.shared == Some(false) && f.project_id.is_none()
    {
        return Err(invalid("Conflicting scope"));
    }
    let scope = explicit || f.shared == Some(true);
    Ok((f, scope))
}

#[cfg(test)]
pub async fn create(db: &mut Db, actor: &str, input: Value) -> Result<Value> {
    Ok(json!(insert(db, actor, creation(input)?).await?))
}

pub(super) fn creation(input: Value) -> Result<Fields> {
    let (f, explicit) = fields(input)?;
    if !explicit {
        return Err(invalid("Specify project_id or use null for shared memory"));
    }
    Ok(f)
}

pub(super) async fn insert(db: &mut Db, actor: &str, f: Fields) -> Result<Memory> {
    let time = now();
    let mut m = Memory {
        id: new_id("mem"),
        title: f.title.ok_or_else(|| invalid("Missing title"))?,
        summary: f.summary.unwrap_or_default(),
        content: f.content.ok_or_else(|| invalid("Missing content"))?,
        kind: f.kind.unwrap_or(Kind::Note),
        project_id: f.project_id,
        tags: f.tags.unwrap_or_default(),
        references: f.references.unwrap_or_default(),
        importance: f.importance.unwrap_or(Importance::Normal),
        status: Status::Active,
        revision: 0,
        created_at: time.clone(),
        updated_at: time,
        created_by: actor.into(),
        updated_by: actor.into(),
    };
    save(db, &mut m, actor, "memories.create").await?;
    Ok(m)
}

pub async fn load(db: &mut Db, id: &str, revision: Option<i64>) -> Result<Memory> {
    let Json(m): Json<Memory> = sqlx::query_scalar(
        "SELECT snapshot FROM memory_revisions
        WHERE memory_id=? AND revision=coalesce(?,(SELECT revision FROM memories WHERE id=?))",
    )
    .bind(id)
    .bind(revision)
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(m)
}

pub async fn redirect(db: &mut Db, id: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT target FROM redirects WHERE source=?")
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn get(db: &mut Db, id: &str) -> Result<Value> {
    let mut resolved = id.to_owned();
    for _ in 0..64 {
        match redirect(db, &resolved).await? {
            Some(target) => resolved = target,
            None => {
                let mut value = json!(load(db, &resolved, None).await?);
                if id != resolved {
                    value["redirected_from"] = json!(id);
                }
                return Ok(value);
            }
        }
    }
    Err(conflict("Too many redirects"))
}

// A moved edge can coalesce with an existing automatic edge. Purging the
// source deletes the receipt proving that the surviving edge has another
// origin. Keep only the immutable event numbers for those ambiguous edges,
// never a copy of the receipt, neighbor IDs or memory text.
// Keep the event scope tied to both endpoints while they still exist.
// A project can contain many sources whose targets moved to other scopes.
pub(super) async fn finalize_merges(db: &mut Db, actor: &str, ids: &[String]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let events: Vec<_> = ids.iter().map(|id| (new_id("evt"), id)).collect();
    let inserted = sqlx::query(
        "WITH moved(merge_id,src,dst,kind) AS (
            SELECT m.id,
                   CASE WHEN e.value->>'source'=m.source THEN m.target ELSE e.value->>'source' END,
                   CASE WHEN e.value->>'target'=m.source THEN m.target ELSE e.value->>'target' END,
                   e.value->>'relation'
            FROM json_each(?1) i CROSS JOIN merges m ON m.id=i.value->>1 CROSS JOIN json_each(m.edges) e
            WHERE m.source IN (e.value->>'source',e.value->>'target')
        ), origins AS MATERIALIZED (
            SELECT merge_id,(SELECT CASE WHEN operation='relations.create'
                                    AND json_extract(details,'$.automatic')=1 THEN seq END
                    FROM activity WHERE operation IN ('relations.create','relations.delete')
                      AND resource_id=m.src AND json_extract(details,'$.target')=m.dst
                      AND json_extract(details,'$.relation')=m.kind ORDER BY seq DESC LIMIT 1) AS event
            FROM moved m WHERE src!=dst
        ), protected AS (
            SELECT merge_id,json_group_array(event ORDER BY event) AS links
            FROM origins WHERE event IS NOT NULL GROUP BY merge_id
        )
        INSERT INTO activity(id,actor,operation,resource_id,created_at,details)
        SELECT i.value->>0,?2,'maintenance.finalize',m.id,?3,
            json_object('source',m.source,'target',m.target,'source_revision',s.revision,
                'protected_links',json(coalesce(p.links,'[]')),
                'projects',json((SELECT json_group_array(DISTINCT project_id ORDER BY project_id)
                            FROM memories WHERE id IN (m.source,m.target) AND project_id IS NOT NULL)))
        FROM json_each(?1) i CROSS JOIN merges m ON m.id=i.value->>1
        CROSS JOIN memories s ON s.id=m.source LEFT JOIN protected p ON p.merge_id=m.id",
    )
    .bind(Json(events))
    .bind(actor)
    .bind(now())
    .execute(db)
    .await?;
    if inserted.rows_affected() != ids.len() as u64 {
        return Err(internal());
    }
    Ok(())
}

pub(super) struct Edit {
    current: Memory,
    change: Change,
}

enum Change {
    Update(Fields, bool),
    Archive,
    Restore {
        revision: Option<i64>,
        keep_current_project: bool,
    },
    Purge {
        confirm: bool,
    },
}

// Check the reviewed revision before interpreting the patch, in the same
// transaction that applies it. A purge always addresses the original ID.
async fn current(db: &mut Db, id: &str, expected: i64, op: Mutation) -> Result<Memory> {
    let m = load(db, id, None).await?;
    if expected != m.revision {
        return Err(stale());
    }
    if op != Mutation::Purge && redirect(db, id).await?.is_some() {
        return Err(conflict("Memory has been merged"));
    }
    if op == Mutation::Restore && m.status == Status::Superseded {
        return Err(conflict("Remove superseding relations first"));
    }
    Ok(m)
}

impl Edit {
    pub(super) async fn archive(db: &mut Db, id: &str, expected: i64) -> Result<Self> {
        Ok(Self {
            current: current(db, id, expected, Mutation::Archive).await?,
            change: Change::Archive,
        })
    }

    pub(super) async fn parse(db: &mut Db, op: Mutation, mut input: Value) -> Result<Self> {
        let obj = input
            .as_object_mut()
            .ok_or_else(|| invalid("Expected an object"))?;
        let id: String = decode(obj.remove("id").ok_or_else(|| invalid("Missing id"))?)?;
        let expected =
            decode(obj.remove("expected_revision").ok_or_else(|| {
                AppError::new(428, "precondition_required", "If-Match required")
            })?)?;
        let current = current(db, &id, expected, op).await?;
        let change = match op {
            Mutation::Update => {
                let (patch, scope) = fields(input)?;
                Change::Update(patch, scope)
            }
            Mutation::Archive => {
                if !obj.is_empty() {
                    return Err(invalid("Unexpected archive fields"));
                }
                Change::Archive
            }
            Mutation::Restore => {
                let revision = obj.remove("revision").map(decode).transpose()?;
                let keep_current_project =
                    obj.remove("keep_current_project").map(decode).transpose()?;
                if keep_current_project.is_some() && revision.is_none() {
                    return Err(invalid(
                        "keep_current_project requires a historical revision",
                    ));
                }
                if !obj.is_empty() {
                    return Err(invalid("Unexpected restore fields"));
                }
                Change::Restore {
                    revision,
                    keep_current_project: keep_current_project.unwrap_or(false),
                }
            }
            Mutation::Purge => {
                let confirm = obj
                    .remove("confirm_merged_source")
                    .map(decode)
                    .transpose()?
                    .unwrap_or(false);
                if !obj.is_empty() {
                    return Err(invalid("Unexpected purge fields"));
                }
                Change::Purge { confirm }
            }
            _ => return Err(missing()),
        };
        Ok(Self { current, change })
    }
}

// Automatic plans already supply a transaction and a JSON patch.
pub async fn mutate(db: &mut Db, actor: &str, op: &str, input: Value) -> Result<Value> {
    let edit = Edit::parse(db, Mutation::parse(op).ok_or_else(missing)?, input).await?;
    Ok(json!(apply(db, actor, edit).await?))
}

async fn purge(db: &mut Db, actor: &str, id: &str, expected: i64, confirm: bool) -> Result<()> {
    // Never follow a redirect for destructive operations. The source's
    // own current revision was checked above under BEGIN IMMEDIATE.
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM redirects WHERE target=?)")
        .bind(id)
        .fetch_one(&mut *db)
        .await?
    {
        return Err(conflict("Cannot purge a memory with incoming redirects"));
    }
    let redirect: Option<String> =
        sqlx::query_scalar("SELECT merge_id FROM redirects WHERE source=?")
            .bind(id)
            .fetch_optional(&mut *db)
            .await?;
    match (confirm, redirect) {
        (false, Some(_)) => {
            return Err(conflict(
                "Undo the merge or explicitly confirm source purge",
            ));
        }
        (true, None) => return Err(conflict("Expected a direct merged source")),
        (true, Some(merge_id)) => finalize_merges(db, actor, &[merge_id]).await?,
        (false, None) => {}
    }
    let targets: Vec<String> =
        sqlx::query_scalar("SELECT target FROM relations WHERE source=? AND relation='supersedes'")
            .bind(id)
            .fetch_all(&mut *db)
            .await?;
    audit(db, actor, "memories.purge", id, Some(expected), json!({})).await?;
    anki_retrieval::remove(db, id)
        .await
        .map_err(|_| internal())?;
    sqlx::query("DELETE FROM memories WHERE id=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    for target in targets {
        graph::sync_status(db, actor, &target).await?;
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum Edited {
    Memory(Box<Memory>),
    Purged { id: String, purged: bool },
}

pub(super) async fn apply(db: &mut Db, actor: &str, edit: Edit) -> Result<Edited> {
    let Edit {
        current: mut m,
        change,
    } = edit;
    let original_project = m.project_id.clone();
    let op = match change {
        Change::Update(f, scope) => {
            if scope {
                m.project_id = f.project_id;
            }
            if let Some(v) = f.title {
                m.title = v;
            }
            if let Some(v) = f.summary {
                m.summary = v;
            }
            if let Some(v) = f.content {
                m.content = v;
            }
            if let Some(v) = f.kind {
                m.kind = v;
            }
            if let Some(v) = f.tags {
                m.tags = v;
            }
            if let Some(v) = f.references {
                m.references = v;
            }
            if let Some(v) = f.importance {
                m.importance = v;
            }
            "memories.update"
        }
        Change::Archive => {
            if m.status != Status::Active {
                return Err(conflict("Only active memories may be archived"));
            }
            m.status = Status::Archived;
            "memories.archive"
        }
        Change::Restore {
            revision,
            keep_current_project,
        } => {
            if let Some(rev) = revision {
                if rev < 1 {
                    return Err(invalid("Invalid historical revision"));
                }
                let mut old = load(db, &m.id, Some(rev)).await?;
                if keep_current_project {
                    old.project_id.clone_from(&original_project);
                } else if let Some(project) = &old.project_id
                    && old.project_id != original_project
                    && !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS(SELECT 1 FROM projects WHERE id=?)",
                    )
                    .bind(project)
                    .fetch_one(&mut *db)
                    .await?
                {
                    return Err(AppError::new(
                        409,
                        "restore_project_missing",
                        "The original project was deleted. To restore this revision in the current scope, set keep_current_project to true.",
                    ));
                }
                old.revision = m.revision;
                m = old;
            }
            m.status = Status::Active;
            "memories.restore"
        }
        Change::Purge { confirm } => {
            purge(db, actor, &m.id, m.revision, confirm).await?;
            return Ok(Edited::Purged {
                id: m.id,
                purged: true,
            });
        }
    };
    if original_project!=m.project_id && sqlx::query_scalar::<_,bool>(
        "SELECT EXISTS(SELECT 1 FROM relations WHERE relation='supersedes' AND (source=?1 OR target=?1))")
        .bind(&m.id).fetch_one(&mut *db).await? {
        return Err(conflict("Remove supersession links before changing scope"));
    }
    save(db, &mut m, actor, op).await?;
    Ok(Edited::Memory(Box::new(m)))
}

/// Sole canonical write path, including merge, undo and supersession changes.
pub async fn save(db: &mut Db, m: &mut Memory, actor: &str, op: &str) -> Result<()> {
    let sections = m.normalize()?;
    if let Some(project) = &m.project_id {
        read::project_exists(db, project).await?;
    }
    m.revision += 1;
    m.updated_by = actor.into();
    m.updated_at = if m.revision == 1 {
        m.created_at.clone()
    } else {
        now()
    };
    let index = review::Index::new(&m.title, &m.content);
    let result=sqlx::query(r#"INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",importance,status,revision,created_at,created_by,updated_at,updated_by,
            content_fingerprint,review_title,review_terms)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)
        ON CONFLICT(id) DO UPDATE SET title=excluded.title,summary=excluded.summary,content=excluded.content,
            kind=excluded.kind,project_id=excluded.project_id,tags=excluded.tags,"references"=excluded."references",
            importance=excluded.importance,status=excluded.status,revision=excluded.revision,
            updated_at=excluded.updated_at,updated_by=excluded.updated_by,
            content_fingerprint=excluded.content_fingerprint,review_title=excluded.review_title,
            review_terms=excluded.review_terms
        WHERE memories.revision=excluded.revision-1"#)
        .bind(&m.id).bind(&m.title).bind(&m.summary).bind(&m.content).bind(m.kind.as_str()).bind(&m.project_id)
        .bind(Json(&m.tags)).bind(Json(&m.references)).bind(m.importance.as_str()).bind(m.status.as_str())
        .bind(m.revision).bind(&m.created_at).bind(&m.created_by).bind(&m.updated_at).bind(&m.updated_by)
        .bind(index.fingerprint).bind(index.title).bind(index.terms)
        .execute(&mut *db).await?;
    if result.rows_affected() != 1 {
        return Err(stale());
    }
    let snapshot = json!(m);
    sqlx::query("INSERT INTO memory_revisions(memory_id,revision,snapshot) VALUES(?,?,?)")
        .bind(&m.id)
        .bind(m.revision)
        .bind(Json(&snapshot))
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM memory_tags WHERE memory_id=?")
        .bind(&m.id)
        .execute(&mut *db)
        .await?;
    sqlx::query("INSERT INTO memory_tags SELECT ?,value FROM json_each(?)")
        .bind(&m.id)
        .bind(Json(&m.tags))
        .execute(&mut *db)
        .await?;
    sqlx::query("DELETE FROM memory_references WHERE memory_id=?")
        .bind(&m.id)
        .execute(&mut *db)
        .await?;
    sqlx::query("INSERT INTO memory_references SELECT ?,key,value->>'path',value->>'symbol',value->>'branch',value->>'commit',value->>'hash' FROM json_each(?)")
        .bind(&m.id).bind(Json(&m.references)).execute(&mut *db).await?;
    sqlx::query("DELETE FROM memory_sections WHERE memory_id=?")
        .bind(&m.id)
        .execute(&mut *db)
        .await?;
    sqlx::query("INSERT INTO memory_sections SELECT ?,key,value->>'heading',value->>'level',value->>'start',value->>'end' FROM json_each(?)")
        .bind(&m.id).bind(Json(sections)).execute(&mut *db).await?;
    anki_retrieval::index(db, &snapshot)
        .await
        .map_err(|_| internal())?;
    // Paired changes use one receipt event with both revision numbers.
    if !matches!(op, "maintenance.merge" | "maintenance.undo") {
        audit(db, actor, op, &m.id, Some(m.revision), json!({})).await?;
    }
    Ok(())
}
