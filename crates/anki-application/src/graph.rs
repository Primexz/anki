use super::*;
use anki_domain::Relation;

pub mod overview;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Edge {
    pub source: String,
    pub target: String,
    pub relation: Relation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub(super) source: String,
    pub(super) target: String,
    pub(super) relation: Relation,
    pub(super) source_revision: Option<i64>,
    pub(super) target_revision: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LinkAction {
    Add,
    Remove,
}

pub async fn change(db: &mut Db, actor: &str, op: &str, request: Change) -> Result<Edge> {
    let action = match op {
        "relations.create" => LinkAction::Add,
        "relations.delete" => LinkAction::Remove,
        _ => return Err(missing()),
    };
    apply(db, actor, action, request).await
}

pub(super) async fn apply(
    db: &mut Db,
    actor: &str,
    action: LinkAction,
    request: Change,
) -> Result<Edge> {
    let edge = Edge {
        source: request.source,
        target: request.target,
        relation: request.relation,
    };
    if edge.source == edge.target {
        return Err(invalid("Cannot relate a memory to itself"));
    }
    let supersedes = edge.relation == Relation::Supersedes;
    let mut scopes = Vec::with_capacity(2);
    for (id, expected) in [
        (&edge.source, request.source_revision),
        (&edge.target, request.target_revision),
    ] {
        if (supersedes && expected.is_none()) || expected.is_some_and(|v| v < 1) {
            return Err(invalid("Supersession requires two positive revisions"));
        }
        let (status, revision, project): (String, i64, Option<String>) =
            sqlx::query_as("SELECT status,revision,project_id FROM memories WHERE id=?")
                .bind(id)
                .fetch_one(&mut *db)
                .await?;
        if expected.is_some_and(|v| v != revision) {
            return Err(stale());
        }
        if memory::redirect(db, id).await?.is_some() {
            return Err(conflict("Use the merge target"));
        }
        if action == LinkAction::Add && status == "archived" {
            return Err(conflict("Cannot link archived memories"));
        }
        scopes.push(project);
    }
    if supersedes && scopes[0] != scopes[1] {
        return Err(conflict("Supersession requires the same project scope"));
    }
    if action == LinkAction::Add {
        insert(db, &edge).await?;
    } else {
        let removed =
            sqlx::query("DELETE FROM relations WHERE source=? AND target=? AND relation=?")
                .bind(&edge.source)
                .bind(&edge.target)
                .bind(edge.relation.as_str())
                .execute(&mut *db)
                .await?;
        if removed.rows_affected() == 0 {
            return Err(missing());
        }
    }
    if edge.relation == Relation::Supersedes {
        sync_status(db, actor, &edge.target).await?;
    }
    let op = match action {
        LinkAction::Add => "relations.create",
        LinkAction::Remove => "relations.delete",
    };
    audit(db, actor, op, &edge.source, None, json!(edge)).await?;
    Ok(edge)
}

pub async fn sync_status(db: &mut Db, actor: &str, id: &str) -> Result<()> {
    let mut m = memory::load(db, id, None).await?;
    if m.status == Status::Archived {
        return Ok(());
    }
    let superseded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM relations WHERE target=? AND relation='supersedes')",
    )
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    let status = if superseded {
        Status::Superseded
    } else {
        Status::Active
    };
    if m.status != status {
        m.status = status;
        memory::save(db, &mut m, actor, "memories.supersession").await?;
    }
    Ok(())
}

pub async fn insert(db: &mut Db, edge: &Edge) -> Result<()> {
    if edge.relation == Relation::Supersedes {
        // UNION visits a node once. Reject an oversized check instead of guessing.
        let (cycle, count): (bool, i64) = sqlx::query_as(
            "WITH RECURSIVE reach(id) AS (
            VALUES(?1) UNION SELECT target FROM relations r JOIN reach ON r.source=reach.id
            WHERE relation='supersedes' LIMIT 10001)
            SELECT coalesce(max(id=?2),0),count(*) FROM reach",
        )
        .bind(&edge.target)
        .bind(&edge.source)
        .fetch_one(&mut *db)
        .await?;
        if cycle || count > 10000 {
            return Err(conflict("Supersession cycle or traversal limit"));
        }
    }
    sqlx::query(
        "INSERT INTO relations(source,target,relation) VALUES(?,?,?) ON CONFLICT DO NOTHING",
    )
    .bind(&edge.source)
    .bind(&edge.target)
    .bind(edge.relation.as_str())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn browse(db: &mut Db, q: read::Query) -> Result<Value> {
    const EDGE_LIMIT: usize = 2000;
    let limit = q.limit(100, 500)?;
    let depth = q.depth.unwrap_or(1);
    if !(1..=4).contains(&depth) {
        return Err(invalid("Depth must be between 1 and 4"));
    }
    let mut ids: Vec<String> = if let Some(root) = &q.root {
        let mut current = root.to_owned();
        for _ in 0..64 {
            let Some(target) = memory::redirect(db, &current).await? else {
                break;
            };
            current = target;
        }
        let root: String = sqlx::query_scalar(
            "SELECT id FROM memories WHERE id=? AND (? OR project_id IS NULL OR project_id=?)",
        )
        .bind(&current)
        .bind(q.all_projects)
        .bind(&q.project)
        .fetch_one(&mut *db)
        .await?;
        vec![root]
    } else {
        sqlx::query_scalar("SELECT id FROM memories WHERE status!='archived' AND (? OR project_id IS NULL OR project_id=?)
            AND NOT EXISTS(SELECT 1 FROM redirects WHERE source=memories.id) ORDER BY id DESC LIMIT ?")
            .bind(q.all_projects).bind(&q.project).bind(limit + 1).fetch_all(&mut *db).await?
    };
    if q.root.is_some() {
        let mut start = 0;
        for _ in 0..depth {
            // Keep one spare slot even when the previous frontier exactly
            // filled the response. Only unseen nodes within depth count.
            let space = limit + 1 - ids.len() as i64;
            if space == 0 || start == ids.len() {
                break;
            }
            let next: Vec<String> = sqlx::query_scalar(
                "WITH frontier AS (SELECT value FROM json_each(?1)),
                neighbors AS (SELECT target AS id FROM relations WHERE source IN frontier
                    UNION SELECT source AS id FROM relations WHERE target IN frontier)
                SELECT m.id FROM neighbors n JOIN memories m ON n.id=m.id
                WHERE m.id NOT IN (SELECT value FROM json_each(?2))
                AND (?3 OR project_id IS NULL OR project_id=?4) AND status!='archived'
                ORDER BY m.id LIMIT ?5",
            )
            .bind(Json(&ids[start..]))
            .bind(Json(&ids))
            .bind(q.all_projects)
            .bind(&q.project)
            .bind(space)
            .fetch_all(&mut *db)
            .await?;
            start = ids.len();
            ids.extend(next);
        }
    }
    let node_overflow = ids.len() > limit as usize;
    ids.truncate(limit as usize);
    let nodes:Vec<Json<Value>>=sqlx::query_scalar("SELECT json_object('id',m.id,'title',title,'kind',kind,'project_id',project_id,
        'revision',revision,'status',status) FROM json_each(?) j JOIN memories m ON m.id=j.value ORDER BY j.key")
        .bind(Json(&ids)).fetch_all(&mut *db).await?;
    let mut edges: Vec<Json<Value>> = sqlx::query_scalar(
        "WITH nodes AS (SELECT value FROM json_each(?1))
        SELECT json_object('source',source,'target',target,'relation',relation)
        FROM relations WHERE source IN nodes AND target IN nodes
        ORDER BY (source=?2 OR target=?2) DESC,source,target,relation LIMIT ?3",
    )
    .bind(Json(&ids))
    .bind(ids.first())
    .bind((EDGE_LIMIT + 1) as i64)
    .fetch_all(db)
    .await?;
    let truncated = node_overflow || edges.len() > EDGE_LIMIT;
    edges.truncate(EDGE_LIMIT);
    Ok(json!({"nodes":nodes,"edges":edges,"truncated":truncated}))
}
