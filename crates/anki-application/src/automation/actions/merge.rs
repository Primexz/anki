use super::*;

// Probe the outgoing and incoming covering indexes separately. Count an
// edge between the endpoints just once and stop before preview would sort
// and deserialize an oversized neighborhood.
pub(super) const INCIDENT_COUNT: &str = "SELECT count(*) FROM (
    SELECT 1 FROM relations WHERE source IN (?1,?2)
    UNION ALL SELECT 1 FROM relations WHERE target IN (?1,?2) AND source NOT IN (?1,?2)
    LIMIT 2001
)";

pub(super) async fn prepare(
    db: &mut Db,
    actor: &str,
    s: &Memory,
    t: &Memory,
    content: Option<&str>,
    rewire: &safety::Rewire<'_>,
) -> Result<maintenance::Merge> {
    // Canonical merge keeps the target kind, importance and summary. A
    // follow-up edit to repair metadata would invalidate the undo receipt.
    let incompatible = || protected_change("Incompatible memories for automatic merge");
    if s.kind != t.kind
        || (s.importance == Importance::High && t.importance != Importance::High)
        || (!s.summary.is_empty() && s.summary != t.summary)
    {
        return Err(incompatible());
    }
    let edges: i64 = sqlx::query_scalar(INCIDENT_COUNT)
        .bind(&s.id)
        .bind(&t.id)
        .fetch_one(&mut *db)
        .await?;
    if edges > 2000 {
        return Err(conflict("Too many edges for automatic merge"));
    }
    let mut request = json!({
        "source":s.id, "target":t.id, "source_revision":s.revision,
        "target_revision":t.revision, "preview":true, "content":content
    });
    let preview = maintenance::merge(db, actor, decode(request.clone())?).await?;
    let merged = preview["content"].as_str().ok_or_else(internal)?;
    // The canonical preview normalizes the entire merged memory, including secrets.
    anki_domain::check_review_text(merged)?;
    if !t.summary.is_empty() && merged != t.content {
        return Err(incompatible());
    }
    // Omitted content uses the canonical merge, which keeps both distinct
    // bodies verbatim. Check a model-written consolidation against each.
    if content.is_some() {
        markdown::check(&[&s.content, &t.content], merged)?;
    }

    // Both originals will resolve to the target title and merged body.
    safety::check_edit(db, s, &t.title, merged).await?;
    safety::check_edit(db, t, &t.title, merged).await?;
    check_changes(db, s, Some(t), Some(rewire)).await?;
    safety::check_moved_edges(db, s, t).await?;
    request["preview"] = json!(false);
    request["preview_token"] = preview["preview_token"].clone();
    decode(request)
}
