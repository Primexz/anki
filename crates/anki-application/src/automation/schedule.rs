//! Local consistency, discovery and retention. Never contact a provider here.
use super::*;
use std::collections::BTreeSet;

const PAGE: i64 = 64;

impl Service {
    pub async fn maintenance_tick(&self) -> Result<()> {
        self.maintenance_tick_with(15, 24, 7).await.map(|_| ())
    }

    /// Process one bounded transaction. True asks the worker to yield and
    /// return soon for another page instead of waiting for the normal poll.
    pub async fn maintenance_tick_with(
        &self,
        interval_minutes: u64,
        daily_hours: u64,
        weekly_days: u64,
    ) -> Result<bool> {
        let (_permit, mut tx) = self.begin_write().await?;
        let (now, last, daily, weekly, mut cursor, mut end, mut backlog, mut clusters): (
            i64,
            i64,
            i64,
            i64,
            Option<String>,
            Option<String>,
            bool,
            bool,
        ) = sqlx::query_as(
            "SELECT unixepoch(),incremental,daily,weekly,cursor,end_id,backlog,cluster_pass
             FROM maintenance_schedule WHERE singleton=1",
        )
        .fetch_one(&mut *tx)
        .await?;
        let due = |then: i64, n: u64, unit: i64| {
            then == 0 || now - then >= unit.saturating_mul(i64::try_from(n).unwrap_or(i64::MAX))
        };
        let health = cursor.is_none() && due(weekly, weekly_days, DAY);
        let start = cursor.is_none() && (health || due(daily, daily_hours, 3600));
        clusters |= health;
        if start || due(last, interval_minutes, 60) || backlog {
            if start {
                end = sqlx::query_scalar(
                    "SELECT id FROM memories WHERE status='active' ORDER BY id DESC LIMIT 1",
                )
                .fetch_optional(&mut *tx)
                .await?;
                cursor = Some(String::new());
            }
            // Reserve a page for each stream. Even continuous writes can't
            // starve older memories, and a restart resumes the current page.
            let dirty: Vec<String> = sqlx::query_scalar(
                "DELETE FROM maintenance_dirty WHERE seq IN (
                    SELECT seq FROM maintenance_dirty ORDER BY seq LIMIT ?
                 ) RETURNING memory_id",
            )
            .bind(PAGE)
            .fetch_all(&mut *tx)
            .await?;
            let more = dirty.len() == PAGE as usize;
            let mut ids = BTreeSet::from_iter(dirty);
            if let Some(after) = &cursor {
                let page: Vec<String> = sqlx::query_scalar(
                    "SELECT id FROM memories INDEXED BY memories_status
                     WHERE status='active' AND id>? AND id<=? ORDER BY id LIMIT ?",
                )
                .bind(after)
                .bind(&end)
                .bind(PAGE)
                .fetch_all(&mut *tx)
                .await?;
                background::discover(&mut tx, &page, clusters).await?;
                cursor = if page.len() == PAGE as usize {
                    page.last().cloned()
                } else {
                    None
                };
                ids.extend(page);
            }
            for id in ids {
                consistency::verify(&mut tx, &id).await?;
            }
            backlog = cleanup(&mut tx, now).await? || more || cursor.is_some();
            sqlx::query(
                "UPDATE maintenance_schedule SET incremental=?,daily=?,cursor=?,end_id=?,backlog=?,cluster_pass=?
                 WHERE singleton=1",
            )
            .bind(now)
            .bind(if start { now } else { daily })
            .bind(&cursor)
            .bind(end.filter(|_| cursor.is_some()))
            .bind(backlog)
            .bind(clusters && cursor.is_some())
            .execute(&mut *tx)
            .await?;
        }
        if health {
            // SQLite >= 3.51 limits analysis work in PRAGMA optimize.
            sqlx::query("PRAGMA optimize").execute(&mut *tx).await?;
            sqlx::query("UPDATE maintenance_schedule SET weekly=? WHERE singleton=1")
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(backlog)
    }
}

async fn cleanup(db: &mut Db, now: i64) -> Result<bool> {
    let locks = sqlx::query(
        "DELETE FROM maintenance_locks WHERE rowid IN (
        SELECT rowid FROM maintenance_locks WHERE until_at<=? ORDER BY until_at LIMIT 512)",
    )
    .bind(now)
    .execute(&mut *db)
    .await?;
    let receipts = sqlx::query(
        "DELETE FROM maintenance_reviews WHERE rowid IN (
        SELECT rowid FROM maintenance_reviews WHERE expires_at<=? ORDER BY expires_at LIMIT 512)",
    )
    .bind(now - 30 * DAY)
    .execute(&mut *db)
    .await?;
    let background = sqlx::query(
        "DELETE FROM background_reviews WHERE rowid IN (
        SELECT rowid FROM background_reviews WHERE expires_at<=? ORDER BY expires_at LIMIT 512)",
    )
    .bind(now - 30 * DAY)
    .execute(db)
    .await?;
    Ok(locks.rows_affected() == 512
        || receipts.rows_affected() == 512
        || background.rows_affected() == 512)
}
