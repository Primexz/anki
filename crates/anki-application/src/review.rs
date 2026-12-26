//! Rebuildable maintenance projections and read-only review queries.
use super::*;
use std::collections::{BTreeSet, HashSet};

const TERMS: usize = 128;
const MAX_PAIRS: i64 = 1024;

pub struct Index {
    pub fingerprint: Vec<u8>,
    pub title: String,
    pub terms: Vec<u8>,
}

// Keep punctuation for equality, especially operators in code snippets.
pub fn fingerprint(content: &str) -> (String, Vec<u8>) {
    let normalized = content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let digest = Sha256::digest(normalized.as_bytes()).to_vec();
    (normalized, digest)
}

impl Index {
    pub fn new(title: &str, content: &str) -> Self {
        let (normalized, fingerprint) = fingerprint(content);
        let title = words(title).collect::<Vec<_>>().join(" ").to_lowercase();
        // Keep the 128 smallest distinct word hashes. Long documents have
        // bounded comparison cost and edits near the start don't shift a prefix.
        let mut sample = BTreeSet::new();
        let mut seen = HashSet::new();
        for word in words(&normalized) {
            if !seen.insert(word) {
                continue;
            }
            let hash = Sha256::digest(word.as_bytes());
            let mut prefix = [0u8; 8];
            prefix.copy_from_slice(&hash[..8]);
            sample.insert(prefix);
            if sample.len() > TERMS {
                sample.pop_last();
            }
        }
        let terms = sample.into_iter().flatten().collect();
        Self {
            fingerprint,
            title,
            terms,
        }
    }
}
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

// A small batch bounds both the write lock and memory required during upgrades.
// Each commit removes its rows from the partial pending index, so interrupted
// upgrades resume on the next open without changing revisions or audit history.
pub async fn backfill(pool: &SqlitePool) -> Result<()> {
    loop {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let batch: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT id,title,content FROM memories
            WHERE content_fingerprint IS NULL OR review_title IS NULL OR review_terms IS NULL
            ORDER BY id LIMIT 32",
        )
        .fetch_all(&mut *tx)
        .await?;
        let done = batch.len() < 32;
        for (id, title, content) in batch {
            let index = Index::new(&title, &content);
            sqlx::query("UPDATE memories SET content_fingerprint=?,review_title=?,review_terms=? WHERE id=?")
                .bind(index.fingerprint).bind(index.title).bind(index.terms).bind(id)
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        if done {
            return Ok(());
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Duplicate,
    Similar,
    Contradiction,
    Stale,
    Orphan,
}

#[derive(Serialize)]
struct Candidate {
    id: String,
    reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    other_id: Option<String>,
}

// Dice coefficient >= 0.8, with at least four shared distinct words.
// Each set is sorted, so a merge walk only examines each term once.
pub(super) fn similar(a: &[u8], b: &[u8]) -> bool {
    let count = (a.len() + b.len()) / 8;
    let mut left = a.as_chunks::<8>().0.iter().peekable();
    let mut right = b.as_chunks::<8>().0.iter().peekable();
    let mut common = 0;
    while let (Some(x), Some(y)) = (left.peek(), right.peek()) {
        match x.cmp(y) {
            std::cmp::Ordering::Less => {
                left.next();
            }
            std::cmp::Ordering::Greater => {
                right.next();
            }
            std::cmp::Ordering::Equal => {
                common += 1;
                left.next();
                right.next();
            }
        }
    }
    common >= 4 && common * 5 >= count * 2
}

async fn near(db: &mut Db, q: &read::Query) -> Result<Vec<Candidate>> {
    // At most three older neighbors per normalized title or exact file path.
    // Deduplicate repeated refs and pairs before loading the lexical samples.
    let rows: Vec<(String, String, Vec<u8>, Vec<u8>)> = sqlx::query_as(
        "WITH title_matches AS (
            SELECT id, json_group_array(id) OVER (PARTITION BY project_id,review_title
                ORDER BY id ROWS BETWEEN 3 PRECEDING AND 1 PRECEDING) AS neighbors
            FROM memories WHERE status='active' AND review_title!=''
                AND (?1 OR project_id IS NULL OR project_id=?2)
        ), paths AS (
            SELECT DISTINCT m.project_id,r.path,m.id FROM memory_references r
            JOIN memories m ON m.id=r.memory_id
            WHERE m.status='active' AND (?1 OR m.project_id IS NULL OR m.project_id=?2)
        ), path_matches AS (
            SELECT id,json_group_array(id) OVER (PARTITION BY project_id,path
                ORDER BY id ROWS BETWEEN 3 PRECEDING AND 1 PRECEDING) AS neighbors
            FROM paths
        ), pairs AS (
            SELECT t.id,j.value AS other FROM title_matches t,json_each(t.neighbors) j
            UNION SELECT p.id,j.value FROM path_matches p,json_each(p.neighbors) j
        ), bounded AS MATERIALIZED (
            SELECT p.id,p.other FROM pairs p
            JOIN memories a ON a.id=p.id JOIN memories b ON b.id=p.other
            WHERE p.id>p.other AND a.content_fingerprint!=b.content_fingerprint
            ORDER BY p.id DESC,p.other DESC LIMIT ?3
        ) SELECT p.id,p.other,a.review_terms,b.review_terms FROM bounded p
          JOIN memories a ON a.id=p.id JOIN memories b ON b.id=p.other
          ORDER BY p.id DESC,p.other DESC",
    )
    .bind(q.all_projects)
    .bind(&q.project)
    .bind(MAX_PAIRS)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, _, a, b)| similar(a, b))
        .map(|(id, other, _, _)| Candidate {
            id,
            reason: Reason::Similar,
            other_id: Some(other),
        })
        .collect())
}

// SQL handles skipped rows. We only need a count if a whole reason was
// skipped, so a first page doesn't count or evaluate later categories.
macro_rules! page_queries {
    ($select:literal, $order:literal) => {
        (
            concat!($select, " ORDER BY ", $order, " LIMIT ?3 OFFSET ?4"),
            concat!("SELECT count(*) FROM (", $select, ")"),
        )
    };
}

pub async fn candidates(db: &mut Db, q: read::Query) -> Result<Value> {
    use Reason::*;
    let limit = q.limit(100, 500)? as usize;
    let offset = q.offset.unwrap_or_default();
    if offset < 0 {
        return Err(invalid("Offset must be nonnegative"));
    }
    let mut skip = offset;
    let mut out = Vec::with_capacity(limit + 1);
    for reason in [Duplicate, Similar, Contradiction, Stale, Orphan] {
        if out.len() > limit {
            break;
        }
        if q.reason.is_some_and(|filter| filter != reason) {
            continue;
        }
        let remaining = limit + 1 - out.len();
        let (page,count)=match reason {
            Duplicate=>page_queries!(
                "WITH matches AS (
                    SELECT id,lag(id) OVER (PARTITION BY project_id,content_fingerprint ORDER BY id) AS other
                    FROM memories WHERE status='active' AND content_fingerprint IS NOT NULL
                    AND (?1 OR project_id IS NULL OR project_id=?2)
                ) SELECT id,other FROM matches WHERE other IS NOT NULL","id DESC"),
            Similar=>{
                let matches=near(db,&q).await?;
                let skipped=skip.min(matches.len() as i64);
                skip-=skipped;
                out.extend(matches.into_iter().skip(skipped as usize).take(remaining));
                continue;
            }
            Contradiction=>page_queries!(
                "SELECT a.id,b.id FROM relations r
                 JOIN memories a ON a.id=r.source JOIN memories b ON b.id=r.target
                 WHERE r.relation='contradicts' AND a.status='active' AND b.status='active'
                 AND a.project_id IS b.project_id AND (?1 OR a.project_id IS NULL OR a.project_id=?2)",
                 "a.id,b.id"),
            Stale=>page_queries!(
                "SELECT id,NULL FROM memories WHERE status='active'
                 AND (?1 OR project_id IS NULL OR project_id=?2)
                 AND julianday(updated_at)<julianday('now','-90 days')","id"),
            Orphan=>page_queries!(
                "SELECT id,NULL FROM memories m WHERE status='active'
                 AND (?1 OR project_id IS NULL OR project_id=?2)
                 AND NOT EXISTS (SELECT 1 FROM memory_references WHERE memory_id=m.id)
                 AND NOT EXISTS (SELECT 1 FROM relations WHERE source=m.id OR target=m.id)","id"),
        };
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(page)
            .bind(q.all_projects)
            .bind(&q.project)
            .bind(remaining as i64)
            .bind(skip)
            .fetch_all(&mut *db)
            .await?;
        if skip > 0 && rows.is_empty() && q.reason.is_none() {
            let skipped: i64 = sqlx::query_scalar(count)
                .bind(q.all_projects)
                .bind(&q.project)
                .fetch_one(&mut *db)
                .await?;
            skip -= skipped;
        } else {
            skip = 0;
        }
        out.extend(rows.into_iter().map(|(id, other_id)| Candidate {
            id,
            reason,
            other_id,
        }));
    }
    let more = out.len() > limit;
    out.truncate(limit);
    let mut response = json!({"candidates":out});
    if more {
        response["next_offset"] = json!(offset + limit as i64);
    }
    Ok(response)
}
