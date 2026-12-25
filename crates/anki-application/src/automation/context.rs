//! Read-only discovery. Only complete canonical records go into a review.
//! The caller verifies the returned versions and leases them in a short write.
use crate::{Db, error::Result};
use anki_domain::{Importance, Kind, Memory, Status, check_review_text};
use serde_json::{Value, json};
use sqlx::{SqlitePool, types::Json};
use std::collections::{HashMap, HashSet};

mod discovery;
#[cfg(test)]
mod scale;
#[cfg(test)]
mod tests;

// Inspect unescaped fields, including every reference and historical field.
// Never forward search explanations, audit actors or arbitrary snapshot keys.
fn safe(value: &Value) -> bool {
    match value {
        Value::String(text) => check_review_text(text).is_ok(),
        Value::Array(values) => values.iter().all(safe),
        Value::Object(fields) => fields.values().all(safe),
        _ => true,
    }
}

fn evidence(m: &Memory) -> Value {
    json!({"id":m.id, "revision":m.revision, "title":m.title, "kind":m.kind,
        "summary":m.summary, "content":m.content, "tags":m.tags, "references":m.references,
        "importance":m.importance, "updated_at":m.updated_at})
}

type Edge = (String, String, String);
struct Candidate {
    memory: Memory,
    graph: i64,
    adjacent: Vec<Edge>,
}

// Both the projection and the immutable revision must agree. Pinning, scope
// moves and redirects invalidate eligibility even for explicit focus IDs.
async fn load(
    db: &mut Db,
    ids: &[String],
    scope: Option<&Option<String>>,
    space: usize,
) -> Result<Vec<Candidate>> {
    // Batch both covering index probes with the snapshot read. Sparse
    // graphs cost O(incident edges), regardless of cluster size. A 65th
    // edge signals that the dense fallback must check selected pairs.
    type Row = (
        String,
        Option<String>,
        i64,
        i64,
        Json<Memory>,
        Json<Vec<Edge>>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id,e.project_id,e.revision,e.graph_version,r.snapshot,
           CASE WHEN ?2 OR e.graph_version=0 THEN '[]' ELSE (
               SELECT json_group_array(json_array(source,target,relation)) FROM (
                   SELECT source,target,relation FROM relations WHERE source=e.id
                   UNION ALL SELECT source,target,relation FROM relations WHERE target=e.id
                   LIMIT 65
               )
           ) END
         FROM json_each(?1) j CROSS JOIN background_eligible e ON e.id=j.value
         CROSS JOIN memory_revisions r ON r.memory_id=e.id AND r.revision=e.revision
         WHERE (?2 OR e.project_id IS ?3)
           AND NOT EXISTS(SELECT 1 FROM background_jobs WHERE memory_id=e.id AND due_at>unixepoch())
           AND NOT EXISTS(SELECT 1 FROM maintenance_locks WHERE memory_id=e.id AND until_at>unixepoch())
           AND octet_length(r.snapshot)<=?4
         ORDER BY j.key")
        .bind(Json(ids)).bind(scope.is_none()).bind(scope.and_then(Option::as_deref))
        // The stored snapshot also contains author, status and creation fields.
        .bind(space.saturating_add(2048).min(i64::MAX as usize) as i64)
        .fetch_all(db).await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, project, revision, graph, Json(m), Json(adjacent))| {
            (m.id == id && m.project_id == project && m.revision == revision && eligible(&m))
                .then_some(Candidate {
                    memory: m,
                    graph,
                    adjacent,
                })
        })
        .collect())
}

fn eligible(m: &Memory) -> bool {
    m.status == Status::Active
        && m.importance != Importance::Pinned
        && (m.project_id.is_some() || m.kind == Kind::Preference)
}

struct Cluster {
    remaining: usize,
    memories: Vec<Value>,
    relations: Vec<Value>,
    revisions: Vec<Value>,
    ids: HashSet<String>,
}

impl Cluster {
    fn new(anchor: &str, input_tokens: usize) -> Self {
        // Match retrieval's three UTF-8 bytes/token estimate. Reserve 5%
        // plus room for the review ID assigned after assembly.
        let bytes = input_tokens.saturating_mul(3);
        let envelope = json!({"anchor":anchor,"memories":[],"relations":[],"revisions":[]});
        Self {
            remaining: bytes.saturating_sub(bytes / 20 + 96 + envelope.to_string().len()),
            memories: Vec::new(),
            relations: Vec::new(),
            revisions: Vec::new(),
            ids: HashSet::new(),
        }
    }

    async fn offer(&mut self, db: &mut Db, candidate: &Candidate) -> Result<bool> {
        let m = &candidate.memory;
        let mut item = evidence(m);
        item["graph_version"] = json!(candidate.graph);
        let mut size = item.to_string().len() + 1;
        if size > self.remaining || !safe(&item) {
            return Ok(false);
        }
        let mut edges = Vec::new();
        let dense;
        let adjacent = if candidate.adjacent.len() > 64 {
            // For a hub probe only exact pairs in this cluster. Stop once
            // even the shortest possible edge list would exceed the budget.
            dense = sqlx::query_as::<_, Edge>(
                "SELECT source,target,relation FROM json_each(?2) j CROSS JOIN relations
                    WHERE source=?1 AND target=j.value
                 UNION ALL SELECT source,target,relation FROM json_each(?2) j CROSS JOIN relations
                    WHERE target=?1 AND source=j.value LIMIT ?3",
            )
            .bind(&m.id)
            .bind(Json(&self.ids))
            .bind(((self.remaining - size) / 40 + 1) as i64)
            .fetch_all(db)
            .await?;
            &dense
        } else {
            &candidate.adjacent
        };
        for (source, target, relation) in adjacent {
            let other = if source == &m.id { target } else { source };
            if !self.ids.contains(other) {
                continue;
            }
            let edge = json!({"source":source,"target":target,"relation":relation});
            size += edge.to_string().len() + 1;
            if size > self.remaining {
                return Ok(false);
            }
            edges.push(edge);
        }
        self.remaining -= size;
        self.ids.insert(m.id.clone());
        self.memories.push(item);
        self.relations.extend(edges);
        Ok(true)
    }

    async fn add_page(&mut self, db: &mut Db, root: &Memory, page: &[String]) -> Result<()> {
        for chunk in page.chunks(32) {
            if self.remaining < MIN_RECORD {
                break;
            }
            for candidate in load(db, chunk, Some(&root.project_id), self.remaining).await? {
                self.offer(db, &candidate).await?;
            }
        }
        Ok(())
    }

    // Only the immediate prior revision of included records, and only if it
    // fits in full after current evidence. History grants no additional IDs.
    async fn history(&mut self, db: &mut Db, project: &Option<String>) -> Result<()> {
        for item in &self.memories {
            let revision = item["revision"].as_i64().unwrap();
            if revision <= 1 || self.remaining < MIN_RECORD {
                continue;
            }
            let id = item["id"].as_str().unwrap();
            let previous: Option<Json<Memory>> = sqlx::query_scalar(
                "SELECT snapshot FROM memory_revisions WHERE memory_id=? AND revision=?",
            )
            .bind(id)
            .bind(revision - 1)
            .fetch_optional(&mut *db)
            .await?;
            if let Some(Json(m)) = previous
                && m.id == id
                && m.revision == revision - 1
                && &m.project_id == project
                && eligible(&m)
            {
                let old = evidence(&m);
                let bytes = old.to_string().len() + 1;
                if bytes <= self.remaining && safe(&old) {
                    self.remaining -= bytes;
                    self.revisions.push(old);
                }
            }
        }
        Ok(())
    }
}

// Canonical ID, timestamp and required fields with one-byte title and
// content take 222 bytes. Avoid paging a common tag for a few spare bytes.
const MIN_RECORD: usize = 220;

async fn start(
    pool: &SqlitePool,
    anchor: &str,
    input_tokens: usize,
) -> Result<Option<(Cluster, Memory, i64)>> {
    let mut cluster = Cluster::new(anchor, input_tokens);
    if cluster.remaining < MIN_RECORD {
        return Ok(None);
    }
    let ids = [anchor.to_owned()];
    let mut db = pool.acquire().await?;
    let Some(root) = load(&mut db, &ids, None, cluster.remaining).await?.pop() else {
        return Ok(None);
    };
    if !cluster.offer(&mut db, &root).await? {
        return Ok(None);
    }
    Ok(Some((cluster, root.memory, root.graph)))
}

fn context(anchor: &str, cluster: Cluster) -> Value {
    json!({"anchor":anchor,"memories":cluster.memories,"relations":cluster.relations,
        "revisions":cluster.revisions})
}

/// Retry an oversized cluster in the original window. Reuse the normal
/// eligibility and byte checks, without fetching any neighbors or history.
pub(super) async fn assemble_anchor(
    pool: &SqlitePool,
    anchor: &str,
    input_tokens: usize,
) -> Result<Option<Value>> {
    Ok(start(pool, anchor, input_tokens)
        .await?
        .map(|(cluster, _, _)| context(anchor, cluster)))
}

pub(super) async fn assemble(
    pool: &SqlitePool,
    anchor: &str,
    input_tokens: usize,
    excluded: &HashSet<String>,
    hints: &[String],
) -> Result<Option<Value>> {
    let Some((mut cluster, root, graph)) = start(pool, anchor, input_tokens).await? else {
        return Ok(None);
    };
    // Search may need another connection for local embeddings. Do not hold
    // a connection, transaction or application write lock during inference.
    let mut discovery = discovery::Discovery::new(pool, &root, cluster.remaining, hints).await?;
    let mut seen = HashSet::from([anchor.to_owned()]);
    // Count raw postings, including cross-scope and duplicate hits. Do not
    // exhaust a common tag looking for a last note small enough to fit.
    // Productive pages reset the stall budget. Every omitted note retains
    // its own ticket, and each anchor starts its probes at a different ID.
    let mut stalled = 0;
    let mut work = (cluster.remaining / 16).max(512);
    let mut completed = Vec::new();
    while cluster.remaining >= MIN_RECORD
        && stalled < (cluster.remaining / 256).max(256)
        && work > 0
    {
        let mut tx = pool.begin().await?;
        let Some((mut page, reads)) = discovery.next(&mut tx, cluster.remaining).await? else {
            tx.commit().await?;
            break;
        };
        let before = cluster.remaining;
        page.retain(|id| !excluded.contains(id) && seen.insert(id.clone()));
        // Defer completed evidence across page boundaries. A top-ranked
        // lexical hit from an earlier review must not consume space needed
        // by pending work further along the postings list.
        // Leave other focus groups intact for their own anchors. Otherwise
        // an unrelated lexical hit can consume one half of a correction.
        let deferred: HashMap<String, bool> = sqlx::query_as(
            "SELECT j.memory_id,j.due_at IS NULL FROM json_each(?1) i CROSS JOIN background_jobs j
             ON j.memory_id=i.value WHERE j.project_id IS ?2
               AND (j.due_at IS NULL OR j.hint_group IS NOT NULL)",
        )
        .bind(Json(&page))
        .bind(&root.project_id)
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .collect();
        page.retain(|id| {
            if let Some(&done) = deferred.get(id)
                && !hints.contains(id)
            {
                if done {
                    completed.push(id.clone());
                }
                false
            } else {
                true
            }
        });
        cluster.add_page(&mut tx, &root, &page).await?;
        tx.commit().await?;
        work = work.saturating_sub(reads);
        stalled = if cluster.remaining == before {
            stalled + reads
        } else {
            0
        };
    }
    for page in completed.chunks(128) {
        if cluster.remaining < MIN_RECORD {
            break;
        }
        let mut tx = pool.begin().await?;
        cluster.add_page(&mut tx, &root, page).await?;
        tx.commit().await?;
    }
    // Release the read snapshot between pages. The writer rechecks every
    // member's revision, graph version, scope and ticket before leasing.
    let mut tx = pool.begin().await?;
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM background_eligible
        WHERE id=? AND revision=? AND graph_version=? AND project_id IS ?)",
    )
    .bind(anchor)
    .bind(root.revision)
    .bind(graph)
    .bind(&root.project_id)
    .fetch_one(&mut *tx)
    .await?;
    if !current {
        return Ok(None);
    }
    cluster.history(&mut tx, &root.project_id).await?;
    tx.commit().await?;
    Ok(Some(context(anchor, cluster)))
}
