use super::*;

// A merge or supersession changes the global meaning of both IDs. Compare
// just those endpoints. An unqualified note cannot inherit a branch, and
// one branch cannot replace another. Matching hashes alone prove nothing.
fn compatible_branches(s: &Memory, t: &Memory) -> bool {
    let branch = s.references.first().and_then(|r| r.branch.as_ref());
    t.references.first().and_then(|r| r.branch.as_ref()) == branch
        && s.references
            .iter()
            .chain(&t.references)
            .all(|r| r.branch.as_ref() == branch)
}

// Match the checkout client's optional lowercase prefix and case-insensitive
// hex digits. Other legacy hash labels retain exact equality.
pub(super) fn same_hash(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let a = a.strip_prefix("sha256:").unwrap_or(a);
    let b = b.strip_prefix("sha256:").unwrap_or(b);
    a.len() == 64 && a.bytes().all(|c| c.is_ascii_hexdigit()) && a.eq_ignore_ascii_case(b)
}

fn conflicting_hashes(s: &Memory, t: &Memory) -> bool {
    // The hash describes file contents even when a symbol is specified.
    let mut files = HashMap::new();
    s.references.iter().chain(&t.references).any(|r| {
        r.hash.as_ref().is_some_and(|hash| {
            files
                .insert(&r.path, hash)
                .is_some_and(|previous| !same_hash(previous, hash))
        })
    })
}

pub(super) async fn check_references(
    db: &mut Db,
    ids: &[String],
    actions: &[Decision],
    memories: &HashMap<String, Memory>,
) -> Result<()> {
    let mut edits = Vec::new();
    for action in actions {
        match action {
            Decision::Merge { source, target, .. }
            | Decision::Link {
                source,
                target,
                relation: Relation::Supersedes,
            } => {
                let (s, t) = (&memories[source], &memories[target]);
                if !compatible_branches(s, t) {
                    return Err(protected_change(
                        "Use reversible links across branch scopes",
                    ));
                }
                if matches!(action, Decision::Merge { .. }) && conflicting_hashes(s, t) {
                    return Err(protected_change(
                        "Cannot merge different versions of a file",
                    ));
                }
            }
            Decision::Update { source, .. } | Decision::Archive { source } => edits.push(source),
            _ => {}
        }
    }
    if edits.is_empty() {
        return Ok(());
    }

    // One-sided edits can omit the other side of a correction. Examine
    // related evidence from the whole lease, without vetoing changes to
    // unrelated notes in the same review. Group rather than joining every
    // pair of references in a large cluster. Empty branch denotes no scope.
    let conflict: bool = sqlx::query_scalar(
        "WITH evidence AS MATERIALIZED (
            SELECT m.id, m.review_title, j.hint_group, r.path,
                   CASE WHEN (length(r.hash)=64 OR (length(r.hash)=71 AND substr(r.hash,1,7)='sha256:'))
                             AND substr(r.hash,-64) NOT GLOB '*[^0-9a-fA-F]*'
                        THEN lower(substr(r.hash,-64)) ELSE r.hash END AS hash,
                   coalesce(r.branch,'') AS branch,
                   m.id IN (SELECT value FROM json_each(?2)) AS edited
            FROM json_each(?1) i CROSS JOIN memories m ON m.id=i.value
            LEFT JOIN background_jobs j ON j.memory_id=m.id
            LEFT JOIN memory_references r ON r.memory_id=m.id
         )
         SELECT EXISTS(
            SELECT 1 FROM evidence WHERE path IS NOT NULL GROUP BY path
            HAVING max(edited) AND (min(branch)!=max(branch) OR min(hash)!=max(hash))
            UNION ALL
            SELECT 1 FROM evidence WHERE hint_group IS NOT NULL GROUP BY hint_group
            HAVING max(edited) AND min(branch)!=max(branch)
            UNION ALL
            SELECT 1 FROM evidence WHERE review_title!='' GROUP BY review_title
            HAVING max(edited) AND min(branch)!=max(branch)
            UNION ALL
            SELECT 1 FROM evidence WHERE edited GROUP BY id HAVING min(branch)!=max(branch)
         )",
    )
    .bind(crate::Json(ids))
    .bind(crate::Json(edits))
    .fetch_one(db)
    .await?;
    if conflict {
        return Err(protected_change("Preserve conflicting reference evidence"));
    }
    Ok(())
}

// Automatic changes must leave existing merge receipts undoable. Redirect
// sources are inactive with no edges, so only redirect targets can be touched.
// A merge also changes graph versions on both ends of each moved edge. Its
// preview bounds this traversal and a direct contradiction must never be
// silently discarded as a self-loop.
pub(super) async fn check_changes(
    db: &mut Db,
    s: &Memory,
    t: Option<&Memory>,
    rewire: Option<&Rewire<'_>>,
) -> Result<()> {
    let blocked: bool = sqlx::query_scalar(
        "WITH touched(id, relation) AS (
            SELECT ?1, NULL UNION ALL SELECT ?2, NULL WHERE ?2 IS NOT NULL
            UNION ALL SELECT target, relation FROM relations WHERE ?4 AND source=?1
            UNION ALL SELECT source, relation FROM relations WHERE ?4 AND target=?1
         )
         SELECT EXISTS(SELECT 1 FROM touched n JOIN memories m ON m.id=n.id
            WHERE (n.id=?2 AND n.relation='contradicts')
               OR m.importance='pinned' OR m.project_id IS NOT ?3
               OR (m.project_id IS NULL AND m.kind!='preference')
               OR (n.relation IS NOT NULL AND n.id NOT IN (?1,?2) AND (
                   n.id IN (SELECT value FROM json_each(?6)) OR EXISTS(
                   SELECT 1 FROM maintenance_locks l WHERE l.memory_id=n.id
                     AND l.review_id IS NOT NULL AND l.until_at>unixepoch()
                     AND n.id NOT IN (SELECT value FROM json_each(?5))
               )))
               OR EXISTS(
                   SELECT 1 FROM redirects r INDEXED BY redirect_target
                   JOIN merges u ON u.id=r.merge_id JOIN memories src ON src.id=r.source
                   WHERE r.target=m.id AND NOT u.undone
                     AND m.revision=u.target_revision AND m.graph_version=u.target_graph
                     AND src.revision=u.source_revision AND src.graph_version=u.source_graph
               ))",
    )
    .bind(&s.id)
    .bind(t.map(|m| &m.id))
    .bind(&s.project_id)
    .bind(rewire.is_some())
    .bind(rewire.map(|r| crate::Json(r.ids)))
    .bind(rewire.map(|r| crate::Json(r.exclusive)))
    .fetch_one(db)
    .await?;
    if blocked {
        return Err(protected_change(
            "Unsafe automatic change or protected merge",
        ));
    }
    Ok(())
}

pub(super) struct Rewire<'a> {
    pub ids: &'a [String],
    pub exclusive: &'a HashSet<&'a str>,
}

// Manual insertion may just reaffirm an existing edge, without changing
// graph_version. The most recent event, not the actor string, is decisive.
pub(super) async fn edge_needs_change(
    db: &mut Db,
    s: &Memory,
    t: &Memory,
    relation: Relation,
    link: bool,
) -> Result<bool> {
    let (exists, origin): (bool, Option<bool>) = sqlx::query_as(
        "SELECT EXISTS(SELECT 1 FROM relations WHERE source=?1 AND target=?2 AND relation=?3),
            (SELECT operation=?4 AND coalesce(json_extract(details,'$.automatic'),0)=1
             FROM activity WHERE operation IN ('relations.create','relations.delete')
               AND resource_id=?1 AND json_extract(details,'$.target')=?2
               AND json_extract(details,'$.relation')=?3 ORDER BY seq DESC LIMIT 1)",
    )
    .bind(&s.id)
    .bind(&t.id)
    .bind(relation.as_str())
    .bind(if link {
        "relations.delete"
    } else {
        "relations.create"
    })
    .fetch_one(&mut *db)
    .await?;
    // Reasserting an ordinary link must not overwrite its ownership history.
    if link && exists && relation != Relation::Supersedes {
        return Ok(false);
    }
    if exists == link {
        return Err(conflict("Relation already in requested state"));
    }
    let edge = (s.id.as_str(), t.id.as_str(), relation.as_str());
    if !origin.unwrap_or(link) || (!link && protected_edges(db, &[edge]).await?) {
        return Err(protected_change(
            "Cannot reverse a manual relationship decision",
        ));
    }
    Ok(true)
}

// A merge receipt can contain an owner-created edge coalesced with one
// that looks automatic. Trace both endpoints back through earlier merges
// before allowing deletion, collapse to a self-loop or another coalescence.
// After a source purge, its finalization identifies ambiguous automatic
// creates. Older events lack that list, so protect pre-finalization edges
// on that target. Missing provenance and oversized histories fail closed.
async fn protected_edges(db: &mut Db, edges: &[(&str, &str, &str)]) -> Result<bool> {
    if edges.is_empty() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE history(src,dst,kind) AS (
            SELECT value->>0,value->>1,value->>2 FROM json_each(?)
            UNION
            SELECT e.value->>'source',e.value->>'target',h.kind
            FROM history h
            CROSS JOIN redirects r INDEXED BY redirect_target
            CROSS JOIN merges u ON u.id=r.merge_id
            CROSS JOIN json_each(u.edges) e
            WHERE r.target IN (h.src,h.dst) AND e.value->>'relation'=h.kind
              AND ((r.target=h.src AND e.value->>'source'=r.source AND e.value->>'target'=h.dst)
                OR (r.target=h.dst AND e.value->>'source'=h.src AND e.value->>'target'=r.source))
            LIMIT 2001
        ), origins AS MATERIALIZED (
            SELECT h.src,h.dst,
                (SELECT CASE WHEN operation='relations.create'
                                  AND json_extract(details,'$.automatic')=1 THEN seq END
                 FROM activity WHERE operation IN ('relations.create','relations.delete')
                   AND resource_id=h.src AND json_extract(details,'$.target')=h.dst
                   AND json_extract(details,'$.relation')=h.kind ORDER BY seq DESC LIMIT 1) AS event
            FROM history h
        )
        SELECT (SELECT count(*)>2000 OR count(event)!=count(*) FROM origins)
            OR EXISTS(SELECT 1 FROM activity f
                WHERE f.seq>(SELECT min(event) FROM origins) AND f.operation='maintenance.finalize'
                  AND CASE WHEN json_type(f.details,'$.protected_links')='array'
                      THEN EXISTS(SELECT 1 FROM json_each(f.details,'$.protected_links')
                                  WHERE value IN (SELECT event FROM origins))
                      ELSE EXISTS(SELECT 1 FROM origins o WHERE o.event<f.seq
                                  AND f.details->>'target' IN (o.src,o.dst)) END)",
    )
    .bind(crate::Json(edges))
    .fetch_one(db)
    .await?)
}

// A merge emits no edge events. A moved manual edge must not inherit an
// automatic create at its destination, or a later unlink could erase it.
// A missing origin (e.g. an earlier rewire) is also protected.
pub(super) async fn check_moved_edges(db: &mut Db, s: &Memory, t: &Memory) -> Result<()> {
    let moved: Vec<(String, String, String, bool)> = sqlx::query_as(
        "WITH moved(src,dst,new_src,new_dst,kind) AS (
            SELECT source,target,?2,target,relation FROM relations WHERE source=?1
            UNION ALL SELECT source,target,source,?2,relation FROM relations WHERE target=?1
        ), history AS MATERIALIZED (
            SELECT src,dst,new_src,new_dst,kind,
                (SELECT CASE
                    WHEN operation='relations.create' AND json_extract(details,'$.automatic')=1
                        THEN 'automatic'
                    WHEN operation='relations.delete' AND coalesce(json_extract(details,'$.automatic'),0)=0
                        THEN 'removed' END
                 FROM activity WHERE operation IN ('relations.create','relations.delete')
                   AND resource_id=m.new_src AND json_extract(details,'$.target')=m.new_dst
                   AND json_extract(details,'$.relation')=m.kind ORDER BY seq DESC LIMIT 1) AS destination
            FROM moved m
        )
        SELECT src,dst,kind,destination IS 'removed' FROM history
            WHERE new_src=new_dst OR destination IN ('automatic','removed')",
    )
    .bind(&s.id)
    .bind(&t.id)
    .fetch_all(&mut *db)
    .await?;
    let edges: Vec<_> = moved
        .iter()
        .map(|(src, dst, kind, _)| (src.as_str(), dst.as_str(), kind.as_str()))
        .collect();
    if moved.iter().any(|row| row.3) || protected_edges(db, &edges).await? {
        return Err(protected_change(
            "Merge would reverse a manual relationship decision",
        ));
    }
    Ok(())
}

// Compare adjacent revisions field by field. An unrelated metadata edit
// cannot turn a previous automatic edit into an owner decision. Look up
// provenance only for changes that would reinstate a discarded value.
pub(super) async fn check_edit(db: &mut Db, m: &Memory, title: &str, content: &str) -> Result<()> {
    if m.revision <= 1 || (title == m.title && content == m.content) {
        return Ok(());
    }
    let restored_title = (title != m.title).then_some(title);
    let restored_body =
        (content != m.content).then(|| content.trim_matches([' ', '\t', '\n', '\r']));
    let reversal: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM memory_revisions old
            CROSS JOIN memory_revisions changed ON changed.memory_id=old.memory_id
                AND changed.revision=old.revision+1
            WHERE old.memory_id=?1 AND old.revision<?2
              AND ((?3 IS NOT NULL AND old.snapshot->>'title'=?3
                        AND changed.snapshot->>'title'!=old.snapshot->>'title')
                OR (?4 IS NOT NULL AND trim(old.snapshot->>'content',char(9,10,13,32))=?4
                        AND changed.snapshot->>'content'!=old.snapshot->>'content'))
              AND EXISTS(SELECT 1 FROM activity a
                  WHERE a.operation IN ('memories.update','memories.restore')
                    AND a.resource_id=changed.memory_id
                    AND a.revision=changed.revision AND coalesce(json_extract(a.details,'$.automatic'),0)=0)
        )",
    )
    .bind(&m.id)
    .bind(m.revision)
    .bind(restored_title)
    .bind(restored_body)
    .fetch_one(db)
    .await?;
    if reversal {
        return Err(protected_change(
            "Cannot reinstate text replaced by a manual edit",
        ));
    }
    Ok(())
}

// An owner may restore a note or undo an automatic merge during the same
// maintenance cycle. Respect the resulting revision until it changes again.
pub(super) async fn check_owner_changes(db: &mut Db, plan: &Plan<'_>) -> Result<()> {
    let ids: Vec<_> = plan.exclusive.union(&plan.updates).collect();
    if ids.is_empty() {
        return Ok(());
    }
    let blocked: bool = sqlx::query_scalar(
        "WITH affected AS (
            SELECT id,revision FROM memories WHERE id IN (SELECT value FROM json_each(?))
        )
        SELECT EXISTS(SELECT 1 FROM activity a JOIN affected m
            ON a.resource_id=m.id AND a.revision=m.revision
            WHERE operation IN ('memories.restore','memories.supersession')
                AND coalesce(json_extract(details,'$.automatic'),0)=0)
        OR EXISTS(SELECT 1 FROM merges u JOIN affected m
            ON (u.source=m.id AND u.source_revision+1=m.revision)
            OR (u.target=m.id AND u.target_revision+1=m.revision)
            WHERE u.undone)",
    )
    .bind(crate::Json(ids))
    .fetch_one(db)
    .await?;
    if blocked {
        return Err(protected_change("Cannot reverse an owner restoration"));
    }
    Ok(())
}
