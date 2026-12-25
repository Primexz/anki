use super::*;
use graph::Edge;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Merge {
    source: String,
    target: String,
    source_revision: i64,
    target_revision: i64,
    content: Option<String>,
    preview_token: Option<String>,
    #[serde(default = "preview_by_default")]
    preview: bool,
}

fn preview_by_default() -> bool {
    true
}

async fn versions(db: &mut Db, source: &str, target: &str) -> Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT s.graph_version,t.graph_version FROM memories s,memories t WHERE s.id=? AND t.id=?",
    )
    .bind(source)
    .bind(target)
    .fetch_one(db)
    .await?)
}

async fn clear_edges(db: &mut Db, source: &str, target: &str) -> Result<()> {
    sqlx::query("DELETE FROM relations WHERE source IN (?1,?2) OR target IN (?1,?2)")
        .bind(source)
        .bind(target)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum MergeResult {
    Preview {
        preview: bool,
        preview_token: String,
        source: String,
        target: String,
        source_revision: i64,
        target_revision: i64,
        content: String,
        memory: Memory,
        affected_edges: usize,
    },
    Applied {
        id: String,
        preview: bool,
        source: String,
        target: String,
        source_revision: i64,
        target_revision: i64,
        memory: Memory,
    },
}

pub async fn merge(db: &mut Db, actor: &str, request: Merge) -> Result<Value> {
    Ok(json!(execute_merge(db, actor, request).await?))
}

pub(super) async fn execute_merge(db: &mut Db, actor: &str, request: Merge) -> Result<MergeResult> {
    let Merge {
        source,
        target,
        source_revision,
        target_revision,
        content,
        preview_token,
        preview,
    } = request;
    if source == target || source_revision < 1 || target_revision < 1 {
        return Err(invalid(
            "Expected distinct memories with positive revisions",
        ));
    }
    let mut s = memory::load(db, &source, None).await?;
    let mut t = memory::load(db, &target, None).await?;
    let stale_preview = || {
        AppError::new(
            412,
            "stale_preview",
            "Merge inputs changed. Request a fresh preview and retry.",
        )
    };
    if (source_revision, target_revision) != (s.revision, t.revision) {
        return Err(if preview { stale() } else { stale_preview() });
    }
    if s.status != Status::Active || t.status != Status::Active || s.project_id != t.project_id {
        return Err(conflict("Merge requires active memories in the same scope"));
    }
    let depth:i64=sqlx::query_scalar("WITH RECURSIVE tree(id,depth) AS (
        VALUES(?,1) UNION ALL SELECT source,depth+1 FROM redirects JOIN tree ON target=tree.id WHERE depth<64)
        SELECT max(depth) FROM tree").bind(&source).fetch_one(&mut *db).await?;
    if depth >= 64 {
        return Err(conflict("Redirect depth exceeded"));
    }
    t.content = content.unwrap_or_else(|| {
        if s.content == t.content {
            t.content.clone()
        } else {
            format!("{}\n\n{}", t.content, s.content)
        }
    });
    // A JSON tuple frames arbitrary IDs and Markdown unambiguously. During
    // apply, BEGIN IMMEDIATE protects this snapshot through the link rewrite.
    let graph_versions = versions(db, &source, &target).await?;
    let payload = serde_json::to_vec(&(
        "anki.merge.v1",
        &source,
        &target,
        s.revision,
        t.revision,
        graph_versions,
        &t.content,
    ))
    .map_err(|_| internal())?;
    let token = format!("{:x}", Sha256::digest(payload));
    if !preview && preview_token.as_deref() != Some(token.as_str()) {
        return Err(stale_preview());
    }
    for tag in &s.tags {
        if !t.tags.contains(tag) {
            t.tags.push(tag.clone());
        }
    }
    for reference in &s.references {
        if !t.references.contains(reference) {
            t.references.push(reference.clone());
        }
    }
    t.normalize()?;
    let edges:Vec<Json<Edge>>=sqlx::query_scalar("SELECT json_object('source',source,'target',target,'relation',relation)
        FROM relations WHERE source IN (?1,?2) OR target IN (?1,?2) ORDER BY source,target,relation LIMIT 2001")
        .bind(&source).bind(&target).fetch_all(&mut *db).await?;
    if edges.len() > 2000 {
        return Err(conflict("Too many edges for one merge"));
    }
    if preview {
        let affected = edges
            .iter()
            .filter(|e| e.source == source || e.target == source)
            .count();
        return Ok(MergeResult::Preview {
            preview,
            preview_token: token,
            source,
            target,
            source_revision,
            target_revision,
            content: t.content.clone(),
            memory: t,
            affected_edges: affected,
        });
    }
    // Snapshot both directions before coalescing duplicates and dropping self-loops.
    sqlx::query("DELETE FROM relations WHERE source=?1 OR target=?1")
        .bind(&source)
        .execute(&mut *db)
        .await?;
    for Json(e) in &edges {
        let mut edge = e.clone();
        if edge.source == source {
            edge.source = target.clone();
        } else if edge.target == source {
            edge.target = target.clone();
        } else {
            continue;
        }
        if edge.source != edge.target {
            graph::insert(db, &edge).await?;
        }
    }
    s.status = Status::Superseded;
    memory::save(db, &mut s, actor, "maintenance.merge").await?;
    memory::save(db, &mut t, actor, "maintenance.merge").await?;
    let id = new_id("mrg");
    let (sg, tg) = versions(db, &source, &target).await?;
    sqlx::query("INSERT INTO merges(id,source,target,source_revision,target_revision,source_graph,target_graph,edges) VALUES(?,?,?,?,?,?,?,?)")
        .bind(&id).bind(&source).bind(&target).bind(s.revision).bind(t.revision).bind(sg).bind(tg).bind(Json(edges)).execute(&mut *db).await?;
    sqlx::query("INSERT INTO redirects(source,target,merge_id) VALUES(?,?,?)")
        .bind(&source)
        .bind(&target)
        .bind(&id)
        .execute(&mut *db)
        .await?;
    audit(
        db,
        actor,
        "maintenance.merge",
        &id,
        None,
        json!({"source":source,"target":target,"source_revision":s.revision,"target_revision":t.revision}),
    )
    .await?;
    receipt(db, &id).await
}

pub(super) async fn receipt(db: &mut Db, id: &str) -> Result<MergeResult> {
    let (source, target, sr, tr): (String, String, i64, i64) = sqlx::query_as(
        "SELECT source,target,source_revision,target_revision FROM merges WHERE id=?",
    )
    .bind(id)
    .fetch_one(&mut *db)
    .await?;
    let memory = memory::load(db, &target, Some(tr)).await?;
    Ok(MergeResult::Applied {
        id: id.into(),
        preview: false,
        source,
        target,
        source_revision: sr,
        target_revision: tr,
        memory,
    })
}

#[derive(Serialize)]
pub(super) struct Undone {
    id: String,
    undone: bool,
    source: String,
    target: String,
    source_revision: i64,
    target_revision: i64,
}

pub(super) async fn undo(db: &mut Db, actor: &str, id: &str) -> Result<Undone> {
    type Record = (String, String, i64, i64, i64, i64, Json<Vec<Edge>>, bool);
    let (source,target,sr,tr,sg,tg,Json(edges),undone):Record=sqlx::query_as("SELECT source,target,source_revision,target_revision,source_graph,target_graph,edges,undone FROM merges WHERE id=?")
        .bind(id).fetch_one(&mut *db).await?;
    if undone {
        return Err(conflict("Already undone"));
    }
    let revisions: (i64, i64) = sqlx::query_as(
        "SELECT s.revision,t.revision FROM memories s,memories t WHERE s.id=? AND t.id=?",
    )
    .bind(&source)
    .bind(&target)
    .fetch_one(&mut *db)
    .await?;
    if revisions != (sr, tr) {
        return Err(stale());
    }
    if versions(db, &source, &target).await? != (sg, tg) {
        return Err(conflict("Graph changed since merge"));
    }
    let mut s = memory::load(db, &source, Some(sr - 1)).await?;
    let mut t = memory::load(db, &target, Some(tr - 1)).await?;
    s.revision = sr;
    t.revision = tr;
    clear_edges(db, &source, &target).await?;
    for e in edges {
        graph::insert(db, &e).await?;
    }
    sqlx::query("DELETE FROM redirects WHERE merge_id=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    sqlx::query("UPDATE merges SET undone=1 WHERE id=?")
        .bind(id)
        .execute(&mut *db)
        .await?;
    memory::save(db, &mut s, actor, "maintenance.undo").await?;
    memory::save(db, &mut t, actor, "maintenance.undo").await?;
    audit(
        db,
        actor,
        "maintenance.undo",
        id,
        None,
        json!({"source":source,"target":target,"source_revision":s.revision,"target_revision":t.revision}),
    )
    .await?;
    Ok(Undone {
        id: id.into(),
        undone: true,
        source,
        target,
        source_revision: s.revision,
        target_revision: t.revision,
    })
}
