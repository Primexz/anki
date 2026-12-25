//! Only version tuples, lock ownership and counters cross the transaction
//! boundary. Build provider context before taking the writer lock.
mod queue;
pub(super) use queue::discover;

use super::*;
use std::collections::{HashMap, HashSet};

#[derive(Serialize, Deserialize)]
struct Version {
    id: String,
    revision: i64,
    graph: i64,
}

enum Check<'a> {
    BeforeLease(i64),
    BeforeApply(&'a str),
}

#[derive(Default)]
pub(super) struct Tickets {
    pub newer: HashSet<String>,
    pub incomplete: HashSet<String>,
    retries: HashMap<String, i64>,
}

// Capturing a correction changes scheduling without changing either
// revision or graph version. Inspect only this lease and same-scope peers
// under the writer lock, before any action can delete their tickets.
async fn tickets(db: &mut Db, review: &str) -> Result<Tickets> {
    // Overlapping captures can grow a group. Count pending peers once
    // per distinct group instead of probing them for every leased member.
    type Row = (String, bool, Option<String>, Option<i64>);
    let rows: Vec<Row> = sqlx::query_as(
        "WITH leased AS MATERIALIZED (
            SELECT j.memory_id,j.generation>r.generation AS newer,j.hint_group,j.project_id
            FROM background_reviews r CROSS JOIN maintenance_locks l ON l.review_id=r.review_id
            CROSS JOIN background_jobs j ON j.memory_id=l.memory_id
            WHERE r.review_id=? AND r.expires_at>unixepoch() AND l.until_at>unixepoch()
              AND j.project_id IS r.project_id
              AND (j.generation>r.generation OR j.hint_group IS NOT NULL)
         ), groups_in_review AS MATERIALIZED (
            SELECT hint_group,project_id,count(*) AS included FROM leased
            WHERE NOT newer AND hint_group IS NOT NULL GROUP BY hint_group,project_id
         ), partial AS MATERIALIZED (
            SELECT g.hint_group,max(p.due_at) AS latest FROM groups_in_review g
            CROSS JOIN background_jobs p INDEXED BY background_hints ON p.hint_group=g.hint_group
            WHERE p.project_id IS g.project_id AND p.due_at IS NOT NULL
            GROUP BY g.hint_group,g.included HAVING count(*)>g.included
         )
         SELECT l.memory_id,l.newer,p.hint_group,p.latest FROM leased l
         LEFT JOIN partial p ON p.hint_group=l.hint_group",
    )
    .bind(review)
    .fetch_all(db)
    .await?;
    let mut tickets = Tickets::default();
    for (id, newer, group, latest) in rows {
        if newer {
            tickets.newer.insert(id);
        } else if let (Some(group), Some(latest)) = (group, latest) {
            tickets.incomplete.insert(id);
            tickets.retries.insert(group, latest);
        }
    }
    Ok(tickets)
}

impl Tickets {
    // Rescheduling advances generation. Both the normal completion and
    // failure paths below then leave the entire pending group together.
    async fn retry_incomplete(&self, db: &mut Db, review: &str, delay: i64) -> Result<()> {
        for (group, latest) in &self.retries {
            sqlx::query(
                "UPDATE background_jobs INDEXED BY background_hints
                 SET due_at=max(?1,unixepoch()+?2)
                 WHERE hint_group=?3 AND due_at IS NOT NULL
                   AND project_id IS (SELECT project_id FROM background_reviews WHERE review_id=?4)
                   AND generation<=(SELECT generation FROM background_reviews WHERE review_id=?4
                                   AND expires_at>unixepoch())",
            )
            .bind(latest)
            .bind(delay)
            .bind(group)
            .bind(review)
            .execute(&mut *db)
            .await?;
        }
        Ok(())
    }
}

impl Service {
    pub async fn maintenance_next(&self, input_tokens: usize) -> Result<Option<Value>> {
        self.maintenance_next_for(input_tokens, "").await
    }

    pub async fn maintenance_next_for(
        &self,
        input_tokens: usize,
        config_id: &str,
    ) -> Result<Option<Value>> {
        // A bad or oversized anchor must not starve the next eligible one.
        // Bound retries even when concurrent workers race for the same page.
        for _ in 0..8 {
            let Some(job) = queue::next(&self.pool, config_id).await? else {
                return Ok(None);
            };
            let budget = input_tokens.min(job.input_cap.unwrap_or(usize::MAX));
            let mut context =
                context::assemble(&self.pool, &job.anchor, budget, &HashSet::new(), &job.hints)
                    .await?;
            // The reduced budget can be smaller than the current revision
            // when only optional evidence pushed the original request over.
            if context.is_none() && budget < input_tokens {
                context = context::assemble_anchor(&self.pool, &job.anchor, input_tokens).await?;
            }
            let versions = context
                .as_ref()
                .map(|value| snapshot(value, &job.anchor))
                .transpose()?;
            let (_permit, mut tx) = self.begin_write().await?;
            if !job.ready(&mut tx).await? {
                tx.rollback().await?;
                continue;
            }
            let (Some(mut value), Some(versions)) = (context, versions) else {
                job.postpone(&mut tx).await?;
                queue::advance(&mut tx).await?;
                tx.commit().await?;
                continue;
            };
            if !current(
                &mut tx,
                &versions,
                job.project.as_deref(),
                Check::BeforeLease(job.generation),
            )
            .await?
            {
                tx.rollback().await?;
                continue;
            }
            let id = Uuid::now_v7().to_string();
            sqlx::query(
                "INSERT INTO background_reviews(review_id,anchor,project_id,generation,versions,expires_at)
                 VALUES(?,?,?,?,?,unixepoch()+?)",
            )
            .bind(&id)
            .bind(&job.anchor)
            .bind(&job.project)
            .bind(job.generation)
            .bind(Json(&versions))
            .bind(LEASE)
            .execute(&mut *tx)
            .await?;
            let locked = sqlx::query(
                "INSERT INTO maintenance_locks(memory_id,review_id,until_at)
                 SELECT v.value->>'id',r.review_id,r.expires_at
                 FROM background_reviews r,json_each(r.versions) v WHERE r.review_id=?
                 ON CONFLICT(memory_id) DO UPDATE SET
                    review_id=excluded.review_id,until_at=excluded.until_at WHERE until_at<=unixepoch()",
            )
            .bind(&id).execute(&mut *tx).await?;
            if locked.rows_affected() != versions.len() as u64 {
                return Err(conflict("Memory already leased"));
            }
            queue::advance(&mut tx).await?;
            tx.commit().await?;
            value["review_id"] = json!(id);
            return Ok(Some(value));
        }
        Ok(None)
    }

    pub async fn maintenance_finish(&self, review_id: &str, mut proposal: Value) -> Result<Value> {
        proposal.sort_all_objects();
        let hash = Sha256::digest(serde_json::to_vec(&proposal).map_err(|_| internal())?).to_vec();
        let (_permit, mut tx) = self.begin_write().await?;
        type Row = (
            Option<String>,
            Json<Vec<Version>>,
            bool,
            Option<Vec<u8>>,
            Option<Json<Value>>,
        );
        let (project, Json(versions), valid, old_hash, receipt): Row = sqlx::query_as(
            "SELECT project_id,versions,expires_at>unixepoch() AND NOT paused,proposal_hash,receipt
             FROM background_reviews CROSS JOIN background_state WHERE review_id=?",
        )
        .bind(review_id)
        .fetch_one(&mut *tx)
        .await?;
        if let Some(Json(receipt)) = receipt {
            if old_hash.as_ref() != Some(&hash) {
                return Err(conflict("Review already resolved with different input"));
            }
            return Ok(receipt);
        }
        if !valid
            || !current(
                &mut tx,
                &versions,
                project.as_deref(),
                Check::BeforeApply(review_id),
            )
            .await?
        {
            return Err(stale());
        }
        let ids: Vec<_> = versions.into_iter().map(|v| v.id).collect();
        let tickets = tickets(&mut tx, review_id).await?;
        sqlx::query("UPDATE background_state SET applying=1")
            .execute(&mut *tx)
            .await?;
        let outcome = AUTOMATIC
            .scope(
                (),
                actions::apply_proposal(&mut tx, "maintenance", proposal, &ids, &tickets),
            )
            .await?;
        // A skip or an unrelated edit must not detach a partial group.
        tickets.retry_incomplete(&mut tx, review_id, DAY).await?;
        // Never consume a new focus hint received while the model was running.
        // Save post-action versions so our own changes do not cause a loop.
        sqlx::query(
            "UPDATE background_jobs AS j SET due_at=NULL,pending_at=NULL,fresh=0,
                hint_group=NULL,reviewed_at=unixepoch(),
                (reviewed_revision,reviewed_graph)=(SELECT revision,graph_version FROM memories WHERE id=j.memory_id)
             WHERE memory_id IN (SELECT memory_id FROM maintenance_locks WHERE review_id=?1)
               AND due_at IS NOT NULL AND generation<=(SELECT generation FROM background_reviews WHERE review_id=?1)",
        )
        .bind(review_id).execute(&mut *tx).await?;
        // Whitelist the receipt fields. No generated text belongs in storage.
        #[derive(Serialize, Deserialize)]
        struct Counts {
            applied: u32,
            links_created: u32,
            updated: u32,
            merged: u32,
            archived: u32,
        }
        let counts: Counts = serde_json::from_value(outcome).map_err(|_| internal())?;
        let receipt = json!(counts);
        sqlx::query(
            "UPDATE background_state SET applying=0,last_success=unixepoch(),
                links_created=links_created+?,updated=updated+?,merged=merged+?,archived=archived+?",
        )
        .bind(counts.links_created)
        .bind(counts.updated)
        .bind(counts.merged)
        .bind(counts.archived)
        .execute(&mut *tx).await?;
        let resolved = sqlx::query(
            "UPDATE background_reviews SET proposal_hash=?,receipt=?,versions='[]'
            WHERE review_id=? AND expires_at>unixepoch()",
        )
        .bind(hash)
        .bind(Json(&receipt))
        .bind(review_id)
        .execute(&mut *tx)
        .await?;
        if resolved.rows_affected() != 1 {
            return Err(stale());
        }
        unlock(&mut tx, review_id).await?;
        tx.commit().await?;
        Ok(receipt)
    }

    pub async fn maintenance_defer(&self, review_id: &str, delay_seconds: u64) -> Result<()> {
        // A reindex may have rejected finish. Wait for it before releasing
        // the assignment instead of leaving the whole cluster leased.
        let _permit = self
            .writes
            .serialize(self.writes.admission.read().await)
            .await;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let delay = delay_seconds.min(365 * DAY as u64) as i64;
        tickets(&mut tx, review_id)
            .await?
            .retry_incomplete(&mut tx, review_id, delay)
            .await?;
        // An expired attempt must never push back a replacement worker's job.
        // A failed request delays the whole cluster, not just its anchor.
        sqlx::query(
            "UPDATE background_jobs SET due_at=unixepoch()+? WHERE due_at IS NOT NULL
              AND generation<=(SELECT generation FROM background_reviews WHERE review_id=?2)
              AND memory_id IN (
                SELECT l.memory_id FROM background_reviews r CROSS JOIN json_each(r.versions) v
                CROSS JOIN memories m ON m.id=v.value->>'id'
                CROSS JOIN maintenance_locks l ON l.memory_id=m.id AND l.review_id=r.review_id
                WHERE r.review_id=?2 AND l.until_at>unixepoch() AND r.expires_at>unixepoch()
                  AND m.revision=v.value->>'revision'
                  AND m.graph_version=v.value->>'graph')",
        )
        .bind(delay)
        .bind(review_id)
        .execute(&mut *tx)
        .await?;
        let removed =
            sqlx::query("DELETE FROM background_reviews WHERE review_id=? AND receipt IS NULL")
                .bind(review_id)
                .execute(&mut *tx)
                .await?;
        if removed.rows_affected() != 0 {
            unlock(&mut tx, review_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn unlock(db: &mut Db, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM maintenance_locks WHERE review_id=?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

fn snapshot(value: &Value, anchor: &str) -> Result<Vec<Version>> {
    let mut ids = HashSet::new();
    let mut versions = Vec::new();
    for memory in value["memories"].as_array().ok_or_else(internal)? {
        let id = memory["id"].as_str().ok_or_else(internal)?;
        if !ids.insert(id) {
            return Err(internal());
        }
        versions.push(Version {
            id: id.into(),
            revision: memory["revision"].as_i64().ok_or_else(internal)?,
            graph: memory["graph_version"].as_i64().ok_or_else(internal)?,
        });
    }
    if value["anchor"] != anchor || !ids.contains(anchor) {
        return Err(internal());
    }
    Ok(versions)
}

// One indexed probe per version, with no SQLite parameter limit per cluster.
// Check the complete set again before any action, including a skip.
async fn current(
    db: &mut Db,
    versions: &[Version],
    project: Option<&str>,
    check: Check<'_>,
) -> Result<bool> {
    let (lease, generation) = match check {
        Check::BeforeLease(generation) => (None, Some(generation)),
        Check::BeforeApply(lease) => (Some(lease), None),
    };
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM json_each(?1) v
         CROSS JOIN background_eligible m ON m.id=v.value->>'id'
         CROSS JOIN background_jobs j ON j.memory_id=m.id
         LEFT JOIN maintenance_locks l ON l.memory_id=m.id
         WHERE m.project_id IS ?2 AND j.project_id IS ?2 AND m.revision=v.value->>'revision' AND m.graph_version=v.value->>'graph'
           AND CASE WHEN ?3 IS NULL THEN coalesce(l.until_at,0)<=unixepoch()
                    AND j.generation<=?4 AND (j.due_at IS NULL OR j.due_at<=unixepoch())
                    ELSE l.review_id=?3 AND l.until_at>unixepoch() END",
    )
    .bind(Json(versions)).bind(project).bind(lease).bind(generation).fetch_one(db).await?;
    Ok(count == versions.len() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scheduling_changes_during_assembly_only_invalidate_included_jobs() -> Result<()> {
        let dir = tempfile::tempdir().unwrap();
        let service = Service::open(dir.path().join("db")).await?;
        let mut versions = Vec::new();
        for title in ["Anchor", "Neighbor", "Other"] {
            let item = service
                .execute(
                    "owner",
                    "memories.create",
                    json!({
                        "title":title,"kind":"preference","content":title,"project_id":null,
                        "idempotency_key":Uuid::now_v7().to_string()
                    }),
                )
                .await?;
            versions.push(Version {
                id: item["id"].as_str().unwrap().to_owned(),
                revision: 1,
                graph: 0,
            });
        }
        service.maintenance_control("run").await?;
        let job = queue::next(service.pool(), "").await?.unwrap();
        let mut db = service.pool().acquire().await?;
        let before = || Check::BeforeLease(job.generation);
        // No scheduling change to either reviewed member. A simultaneous
        // lease or retry for an unrelated note cannot starve this request.
        sqlx::query("UPDATE background_jobs SET due_at=unixepoch()+60 WHERE memory_id=?")
            .bind(&versions[2].id)
            .execute(&mut *db)
            .await?;
        assert!(current(&mut db, &versions[..2], None, before()).await?);
        assert!(!current(&mut db, &versions, None, before()).await?);
        // A hint can change with identical versions and an unchanged due time.
        sqlx::query("UPDATE background_jobs SET hint_group='new' WHERE memory_id=?")
            .bind(&versions[1].id)
            .execute(&mut *db)
            .await?;
        assert!(!current(&mut db, &versions[..2], None, before()).await?);
        let fresh = queue::next(service.pool(), "").await?.unwrap();
        assert!(
            current(
                &mut db,
                &versions[..2],
                None,
                Check::BeforeLease(fresh.generation)
            )
            .await?
        );
        sqlx::query("UPDATE background_jobs SET due_at=unixepoch()+60 WHERE memory_id=?")
            .bind(&versions[1].id)
            .execute(&mut *db)
            .await?;
        assert!(
            !current(
                &mut db,
                &versions[..2],
                None,
                Check::BeforeLease(fresh.generation)
            )
            .await?
        );
        Ok(())
    }
}
