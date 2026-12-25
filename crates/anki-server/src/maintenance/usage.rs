//! Request admission is an atomic SQLite statement. Charge the UTC day of
//! dispatch, even if a response arrives on the following day.
use super::provider::{Failure, Usage};
use crate::App;
use anki_application::AppError;
use sqlx::{Row, SqliteConnection};

pub(super) const JOB_COOLDOWN: u64 = 86_400;

pub(super) struct Health {
    pub requests: i64,
    pub input: i64,
    pub output: i64,
    pub peak: i64,
    pub error: Option<&'static str>,
    pub detail: Option<&'static str>,
    pub retry: Option<String>,
    pub limited: bool,
}

pub(super) async fn health(app: &App) -> Result<Health, AppError> {
    let config = &app.config.maintenance;
    let row = sqlx::query(
        "SELECT coalesce(requests,0) AS requests,coalesce(input_tokens,0) AS input,
         coalesce(output_tokens,0) AS output,coalesce(peak_context_tokens,0) AS peak,
         last_error,requests>=?1 AS limited,
         strftime('%Y-%m-%dT%H:%M:%SZ',CASE
             WHEN requests>=?1 THEN max(retry_at,unixepoch('now','start of day','+1 day'))
             WHEN retry_at>unixepoch() THEN retry_at END,'unixepoch') AS retry
         FROM maintenance_provider LEFT JOIN maintenance_usage ON day=date('now')",
    )
    .bind(config.limits.daily_requests)
    .fetch_one(app.service.pool())
    .await?;
    let (error, detail) = row
        .try_get::<Option<&str>, _>("last_error")?
        .map(Failure::decode)
        .unwrap_or_default();
    let retry: Option<String> = row.try_get("retry")?;
    Ok(Health {
        requests: row.try_get("requests")?,
        input: row.try_get("input")?,
        output: row.try_get("output")?,
        peak: row.try_get("peak")?,
        limited: row.try_get::<Option<bool>, _>("limited")?.unwrap_or(false)
            || retry.is_some() && error == Some(Failure::RateLimited(0).code()),
        error,
        detail,
        retry,
    })
}

// Only the synthetic owner probe uses None. Check the entire leased version
// set in the quota write itself, using the application's eligibility view.
// The statement commits before the worker gets permission to send.
pub(super) async fn reserve(
    app: &App,
    review_id: Option<&str>,
) -> Result<Option<String>, AppError> {
    Ok(sqlx::query_scalar(
        "INSERT INTO maintenance_usage(day,requests)
         SELECT date('now'),1 FROM maintenance_provider WHERE retry_at<=unixepoch()
           AND (?1 IS NULL OR EXISTS(
               SELECT 1 FROM background_reviews r CROSS JOIN background_state s
               WHERE r.review_id=?1 AND r.receipt IS NULL AND r.expires_at>unixepoch()
                 AND NOT s.paused AND json_array_length(r.versions)>0
                 AND json_array_length(r.versions)=(
                     SELECT count(*) FROM json_each(r.versions) v
                     CROSS JOIN background_eligible m ON m.id=v.value->>'id'
                     CROSS JOIN background_jobs j ON j.memory_id=m.id
                     CROSS JOIN maintenance_locks l ON l.memory_id=m.id
                     WHERE m.project_id IS r.project_id AND j.project_id IS r.project_id
                       AND m.revision=v.value->>'revision' AND m.graph_version=v.value->>'graph'
                       AND l.review_id=r.review_id AND l.until_at>unixepoch()
                 )
           ))
         ON CONFLICT(day) DO UPDATE SET requests=requests+1 WHERE requests<?2
         RETURNING day",
    )
    .bind(review_id)
    .bind(app.config.maintenance.limits.daily_requests)
    .fetch_optional(app.service.pool())
    .await?)
}

pub(super) struct Overflow<'a> {
    pub review_id: &'a str,
    pub config_id: &'a str,
    pub estimated_tokens: usize,
    pub indivisible: bool,
}

// The lease binds the anchor to its original job. A pause, deletion, edit
// or newer hint invalidates the association. Never charge unrelated anchors
// for a context mismatch, even while the failed cluster is being retried.
async fn shrink(db: &mut SqliteConnection, overflow: Overflow<'_>) -> Result<i64, AppError> {
    let cap = (overflow.estimated_tokens * 3 / 4).max(256) as i64;
    let failures: Option<i64> = sqlx::query_scalar(
        "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap,failures)
         SELECT r.anchor,?2,?3,1 FROM background_reviews r
         JOIN background_jobs j ON j.memory_id=r.anchor
         WHERE r.review_id=?1 AND r.expires_at>unixepoch() AND r.receipt IS NULL
           AND j.generation<=r.generation AND j.due_at IS NOT NULL
         ON CONFLICT(memory_id,config_id) DO UPDATE SET
           input_cap=max(256,min(excluded.input_cap,input_cap/2)),failures=failures+1
         RETURNING failures",
    )
    .bind(overflow.review_id)
    .bind(overflow.config_id)
    .bind(cap)
    .fetch_optional(&mut *db)
    .await?;
    let Some(failures) = failures else {
        return Ok(0);
    };
    Ok(if overflow.indivisible || failures >= 4 {
        JOB_COOLDOWN as i64
    } else if failures == 1 {
        1
    } else {
        30 << (failures - 2)
    })
}

pub(super) async fn record(
    app: &App,
    day: &str,
    usage: &Usage,
    error: Option<Failure>,
    overflow: Option<Overflow<'_>>,
) -> Result<u64, AppError> {
    let mut tx = app.service.pool().begin_with("BEGIN IMMEDIATE").await?;
    let input = i64::from(usage.prompt_tokens);
    let output = i64::from(usage.completion_tokens);
    sqlx::query(
        "UPDATE maintenance_usage SET input_tokens=input_tokens+?,output_tokens=output_tokens+?,
         peak_context_tokens=max(peak_context_tokens,?) WHERE day=?",
    )
    .bind(input)
    .bind(output)
    .bind(input)
    .bind(day)
    .execute(&mut *tx)
    .await?;
    let delay = if overflow.is_some() || matches!(error, Some(Failure::Rejected(_))) {
        // The provider answered this request. A local conflict or oversized
        // review must not consume the provider's error budget or stall other
        // projects. Keep any concurrent provider-wide cooldown intact.
        sqlx::query(
            "UPDATE maintenance_provider SET failures=0,last_error=?,retry_at=0
             WHERE retry_at<=unixepoch()",
        )
        .bind(error.map(Failure::stored_code))
        .execute(&mut *tx)
        .await?;
        match overflow {
            Some(cluster) => shrink(&mut tx, cluster).await?,
            None => JOB_COOLDOWN as i64,
        }
    } else if let Some(failure) = error {
        let failures: i64 = sqlx::query_scalar("SELECT failures FROM maintenance_provider")
            .fetch_one(&mut *tx)
            .await?;
        let backoff = 30_i64 << failures.clamp(0, 7);
        let delay = match failure {
            Failure::RateLimited(seconds) => backoff.max(seconds.min(86400) as i64),
            Failure::Auth => 3600,
            _ => backoff,
        };
        // A concurrent completion must not shorten a stronger cooldown.
        sqlx::query(
            "UPDATE maintenance_provider SET failures=min(failures+1,8),
                last_error=CASE WHEN retry_at<=unixepoch()+?1 THEN ?2 ELSE last_error END,
                retry_at=max(retry_at,unixepoch()+?1)",
        )
        .bind(delay)
        .bind(failure.stored_code())
        .execute(&mut *tx)
        .await?;
        delay
    } else {
        sqlx::query(
            "UPDATE maintenance_provider SET failures=0,last_error=NULL,retry_at=0
             WHERE retry_at<=unixepoch()",
        )
        .execute(&mut *tx)
        .await?;
        0
    };
    tx.commit().await?;
    Ok(delay as u64)
}

/// Rolling back the vault must not replenish the current UTC day's allowance.
pub(crate) async fn preserve_usage(
    live: &mut SqliteConnection,
    copy: &mut SqliteConnection,
) -> Result<(), sqlx::Error> {
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='maintenance_usage')",
    )
    .fetch_one(&mut *live)
    .await?;
    if !exists {
        return Ok(()); // Upgrading from a home without provider support.
    }
    let today: Option<(String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT day,requests,input_tokens,output_tokens,peak_context_tokens
         FROM maintenance_usage WHERE day=date('now')",
    )
    .fetch_optional(live)
    .await?;
    if let Some((day, requests, input, output, peak)) = today {
        sqlx::query(
            "INSERT INTO maintenance_usage(day,requests,input_tokens,output_tokens,peak_context_tokens)
             VALUES(?,?,?,?,?) ON CONFLICT(day) DO UPDATE SET
               requests=max(requests,excluded.requests),
               input_tokens=max(input_tokens,excluded.input_tokens),
               output_tokens=max(output_tokens,excluded.output_tokens),
               peak_context_tokens=max(peak_context_tokens,excluded.peak_context_tokens)",
        )
        .bind(day)
        .bind(requests)
        .bind(input)
        .bind(output)
        .bind(peak)
        .execute(copy)
        .await?;
    }
    Ok(())
}

#[tokio::test]
async fn reservation_rechecks_lease_scope_and_versions_after_selection() {
    use serde_json::json;
    for change in [
        "UPDATE memories SET revision=revision+1",
        "UPDATE memories SET graph_version=graph_version+1",
        "DELETE FROM memories",
        "UPDATE background_reviews SET project_id='different'",
        "UPDATE background_reviews SET expires_at=unixepoch()",
        "UPDATE maintenance_locks SET review_id='other'",
        "UPDATE maintenance_locks SET until_at=unixepoch()",
        "UPDATE background_state SET paused=1",
        "DELETE FROM background_reviews",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("vault");
        let _lock = crate::lock(&home).unwrap();
        let app = crate::open(&home, "127.0.0.1:7391".parse().unwrap())
            .await
            .unwrap();
        app.service
            .execute(
                "owner",
                "memories.create",
                json!({
                    "title":"Style","content":"Prefer short replies.","kind":"preference",
                    "project_id":null,"idempotency_key":uuid::Uuid::new_v4().to_string()
                }),
            )
            .await
            .unwrap();
        app.service.maintenance_control("run").await.unwrap();
        let review = app.service.maintenance_next(4096).await.unwrap().unwrap();
        let id = review["review_id"].as_str().unwrap();
        sqlx::query(change)
            .execute(app.service.pool())
            .await
            .unwrap();
        assert_eq!(reserve(&app, Some(id)).await.unwrap(), None, "{change}");
        assert_eq!(health(&app).await.unwrap().requests, 0, "{change}");
        app.service.pool().close().await;
    }
}
