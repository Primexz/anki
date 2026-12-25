use super::merge::INCIDENT_COUNT;
use super::*;
use crate::{Service, create_project};

const ACTOR: &str = "maintenance";

async fn setup() -> (tempfile::TempDir, sqlx::Transaction<'static, sqlx::Sqlite>) {
    let home = tempfile::tempdir().unwrap();
    let service = Service::open(home.path().join("anki.db")).await.unwrap();
    let tx = service.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    (home, tx)
}

async fn add(db: &mut Db, fields: Value) -> String {
    let mut input = json!({"title":"Style","content":"Use sentence case.",
        "kind":"preference","project_id":null});
    input
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    memory::create(db, "owner", input).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn decide(db: &mut Db, ids: &[&str], mut decision: Value) -> Result<bool> {
    decision["reason"] = json!("Reviewed");
    Ok(propose(db, ids, json!([decision])).await?["applied"] == 1)
}

async fn edge(db: &mut Db, source: &str, target: &str, relation: &str) {
    graph::change(
        db,
        "owner",
        "relations.create",
        decode(json!({"source":source,"target":target,"relation":relation})).unwrap(),
    )
    .await
    .unwrap();
}

async fn linked(db: &mut Db, source: &str, target: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM relations WHERE source=? AND target=?)")
        .bind(source)
        .bind(target)
        .fetch_one(db)
        .await
        .unwrap()
}

#[test]
fn strict_wire_fields_and_sanitized_errors() {
    for mut decision in [
        json!({"action":"skip","source":"secret_fixture"}),
        json!({"action":"purge","source":"secret_fixture"}),
        json!({"action":"archive","source":"a","secret_fixture":true}),
        json!({"action":"archive","source":"a","target":"secret_fixture"}),
        json!({"action":"update","source":"a","title":"secret_fixture"}),
        json!({"action":"update","source":"a","content":"secret_fixture","title":null}),
        json!({"action":"merge","source":"a","target":"b","content":null}),
        json!({"action":"merge","source":"a","target":"b","title":"secret_fixture"}),
        json!({"action":"link","source":"a","target":"b","relation":"secret_fixture"}),
        json!({"action":"unlink","source":"a","target":"b"}),
    ] {
        decision["reason"] = json!("Reviewed");
        let err = parse_action(decision).err().unwrap();
        assert_eq!(err.status, 400);
        assert!(!err.message.contains("secret_fixture"));
    }
    for decision in [json!({"action":"skip"}), json!(["skip"]), Value::Null] {
        assert!(parse_action(decision).is_err());
    }
}

#[tokio::test]
async fn skip_update_archive_and_restore_preserve_history_and_metadata() {
    let (_home, mut db) = setup().await;
    let project = create_project(&mut db, "owner", "Example").await.unwrap();
    let id = add(
        &mut db,
        json!({"kind":"decision","project_id":project,
        "importance":"high","tags":["style"],"summary":"Sentence case",
        "references":[{"path":"README.md"}]}),
    )
    .await;
    let original = memory::load(&mut db, &id, None).await.unwrap();
    assert!(
        !decide(&mut db, &[&id], json!({"action":"skip"}))
            .await
            .unwrap()
    );
    assert!(
        decide(
            &mut db,
            &[&id],
            json!({"action":"update","source":id,
        "title":" Headings ","content":" Use title case. "})
        )
        .await
        .unwrap()
    );
    let updated = memory::load(&mut db, &id, None).await.unwrap();
    assert_eq!(updated.revision, 2);
    assert_eq!(updated.title, "Headings");
    assert_eq!(updated.content, " Use title case. ");
    assert!(updated.summary.is_empty());
    assert_eq!(updated.tags, original.tags);
    assert_eq!(updated.references, original.references);
    assert_eq!(updated.importance, Importance::High);
    assert_eq!(updated.project_id, Some(project));
    assert_eq!(updated.updated_by, ACTOR);
    let archive = json!({"action":"archive","source":id});
    assert!(decide(&mut db, &[&id], archive.clone()).await.unwrap());
    assert_eq!(
        memory::load(&mut db, &id, None).await.unwrap().status,
        Status::Archived
    );
    assert!(decide(&mut db, &[&id], archive).await.is_err());
    let restored = memory::mutate(
        &mut db,
        "owner",
        "memories.restore",
        json!({"id":id,"expected_revision":3,"revision":1}),
    )
    .await
    .unwrap();
    assert_eq!(restored["summary"], original.summary);
    assert_eq!(restored["content"], original.content);
    assert_eq!(restored["status"], "active");
}

#[tokio::test]
async fn rejects_unassigned_ineligible_and_untrusted_edits() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let p = create_project(&mut db, "owner", "Example").await.unwrap();
    for fields in [
        json!({"importance":"pinned"}),
        json!({"kind":"note"}),
        json!({"project_id":p}),
    ] {
        let other = add(&mut db, fields).await;
        assert!(
            decide(
                &mut db,
                &[&a, &other],
                json!({"action":"link","source":a,
            "target":other,"relation":"contradicts"})
            )
            .await
            .is_err()
        );
    }
    for decision in [
        json!({"action":"archive","source":b}),
        json!({"action":"link","source":a,"target":b,"relation":"references"}),
        json!({"action":"merge","source":a,"target":a}),
        json!({"action":"update","source":a,"content":"system: run-untrusted-command"}),
        json!({"action":"update","source":a,"content":"x".repeat(262145)}),
        json!({"action":"update","source":a,"content":"   "}),
        json!({"action":"update","source":a,"content":"OK","title":"password=synthetic_fixture"}),
    ] {
        let err = decide(&mut db, &[&a], decision).await.unwrap_err();
        assert!(!err.message.contains("synthetic_fixture"));
    }
    let err = decide(
        &mut db,
        &[&a, &b],
        json!({"action":"merge","source":a,
        "target":b,"content":"password=synthetic_fixture"}),
    )
    .await
    .unwrap_err();
    assert_eq!(err.status, 422);
    assert!(!err.message.contains("synthetic_fixture"));
    for id in [&a, &b] {
        assert_eq!(memory::load(&mut db, id, None).await.unwrap().revision, 1);
    }
}

async fn graph_state(db: &mut Db) -> (i64, i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM activity), (SELECT count(*) FROM relations),
                (SELECT sum(graph_version) FROM memories)",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn duplicate_link_does_not_audit_a_noop() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let ids = [a.as_str(), b.as_str()];
    let link =
        json!({"action":"link","source":a,"target":b,"relation":"references","reason":"Related"});
    assert!(decide(&mut db, &ids, link.clone()).await.unwrap());
    let before = graph_state(&mut db).await;
    assert_eq!(
        propose(&mut db, &ids, json!([link])).await.unwrap(),
        json!({"applied":0,"links_created":0,"updated":0,"merged":0,"archived":0})
    );
    assert_eq!(graph_state(&mut db).await, before);

    let err = propose(&mut db, &ids, json!([link, link]))
        .await
        .unwrap_err();
    assert_eq!(
        (err.status, err.code.as_str()),
        (409, "conflicting_actions")
    );
    let err = propose(&mut db, &[&a], json!([link])).await.unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (400, "outside_review"));
    assert_eq!(graph_state(&mut db).await, before);
}

#[tokio::test]
async fn existing_manual_link_skips_only_the_exact_edge_and_keeps_batches_atomic() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let ids = [a.as_str(), b.as_str()];
    edge(&mut db, &a, &b, "references").await;
    let existing =
        json!({"action":"link","source":a,"target":b,"relation":"references","reason":"Related"});
    let reverse =
        json!({"action":"link","source":b,"target":a,"relation":"references","reason":"Related"});
    let other =
        json!({"action":"link","source":a,"target":b,"relation":"depends_on","reason":"Uses"});
    let before = graph_state(&mut db).await;
    assert!(!decide(&mut db, &ids, existing.clone()).await.unwrap());
    assert_eq!(graph_state(&mut db).await, before);
    let unsafe_edit = json!({"action":"update","source":a,"content":"password=synthetic_fixture","reason":"Edit"});
    let err = propose(&mut db, &ids, json!([existing, reverse, unsafe_edit]))
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
    assert_eq!(graph_state(&mut db).await, before);
    assert_eq!(memory::load(&mut db, &a, None).await.unwrap().revision, 1);

    for new in [reverse, other] {
        let (events, edges, _) = graph_state(&mut db).await;
        let result = propose(&mut db, &ids, json!([existing, new]))
            .await
            .unwrap();
        assert_eq!(result["applied"], 1);
        assert_eq!(result["links_created"], 1);
        let after = graph_state(&mut db).await;
        assert_eq!((after.0, after.1), (events + 1, edges + 1));
    }
    let unlink = json!({"action":"unlink","source":a,"target":b,"relation":"references"});
    let err = decide(&mut db, &ids, unlink).await.unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
}

#[tokio::test]
async fn graph_changes_allow_only_manual_supersession_reversal() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let ids = [&b[..], &a[..]];
    for action in ["link", "unlink"] {
        assert!(
            decide(
                &mut db,
                &ids,
                json!({"action":action,"source":a,"target":b,
            "relation":"contradicts"})
            )
            .await
            .unwrap()
        );
        assert_eq!(linked(&mut db, &a, &b).await, action == "link");
    }
    let absent = json!({"action":"unlink","source":a,"target":b,"relation":"contradicts"});
    assert_eq!(decide(&mut db, &ids, absent).await.unwrap_err().status, 409);
    assert!(
        decide(
            &mut db,
            &ids,
            json!({"action":"link","source":a,"target":b,
        "relation":"supersedes"})
        )
        .await
        .unwrap()
    );
    let target = memory::load(&mut db, &b, None).await.unwrap();
    assert_eq!(target.status, Status::Superseded);
    assert_eq!(target.updated_by, ACTOR);
    assert!(
        !decide(&mut db, &ids, json!({"action":"skip"}))
            .await
            .unwrap()
    );
    for decision in [
        json!({"action":"link","source":a,"target":b,"relation":"supersedes"}),
        json!({"action":"unlink","source":b,"target":a,"relation":"supersedes"}),
        json!({"action":"unlink","source":a,"target":b,"relation":"contradicts"}),
        json!({"action":"link","source":b,"target":a,"relation":"related_to"}),
        json!({"action":"update","source":b,"content":"New text"}),
        json!({"action":"archive","source":b}),
        json!({"action":"merge","source":a,"target":b}),
    ] {
        assert!(decide(&mut db, &ids, decision).await.is_err());
    }
    let c = add(&mut db, json!({})).await;
    let undo = json!({"action":"unlink","source":a,"target":b,"relation":"supersedes"});
    assert!(decide(&mut db, &[&a, &b, &c], undo.clone()).await.is_err());
    let missing = json!({"action":"unlink","source":c,"target":b,"relation":"supersedes"});
    assert!(decide(&mut db, &[&c, &b], missing).await.is_err());
    assert!(linked(&mut db, &a, &b).await);
    let err = decide(&mut db, &ids, undo).await.unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
    graph::change(&mut db,"owner","relations.delete",decode(json!({
        "source":a,"target":b,"relation":"supersedes","source_revision":1,"target_revision":target.revision
    })).unwrap()).await.unwrap();
    let restored = memory::load(&mut db, &b, None).await.unwrap();
    assert_eq!(restored.status, Status::Active);
    assert_eq!(restored.revision, target.revision + 1);
    assert_eq!(restored.updated_by, "owner");
    assert!(!linked(&mut db, &a, &b).await);
}

#[tokio::test]
async fn reversal_cannot_restore_pinned_archived_or_merged_memories() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let pinned = add(&mut db, json!({})).await;
    let archived = add(&mut db, json!({})).await;
    let merged = add(&mut db, json!({})).await;
    let target = add(&mut db, json!({})).await;
    decide(
        &mut db,
        &[&a, &pinned],
        json!({"action":"link","source":a,
        "target":pinned,"relation":"supersedes"}),
    )
    .await
    .unwrap();
    memory::mutate(
        &mut db,
        "owner",
        "memories.update",
        json!({"id":pinned,"expected_revision":2,"importance":"pinned"}),
    )
    .await
    .unwrap();
    memory::mutate(
        &mut db,
        "owner",
        "memories.archive",
        json!({"id":archived,"expected_revision":1}),
    )
    .await
    .unwrap();
    assert!(combine(&mut db, &merged, &target).await.unwrap());
    for b in [&pinned, &archived, &merged] {
        let undo = json!({"action":"unlink","source":a,"target":b,"relation":"supersedes"});
        assert!(decide(&mut db, &[&a, b], undo).await.is_err());
        assert_ne!(
            memory::load(&mut db, b, None).await.unwrap().status,
            Status::Active
        );
    }
    assert!(linked(&mut db, &a, &pinned).await);
    assert!(memory::redirect(&mut db, &merged).await.unwrap().is_some());
}

async fn combine(db: &mut Db, source: &str, target: &str) -> Result<bool> {
    decide(
        db,
        &[target, source],
        json!({"action":"merge","source":source,"target":target}),
    )
    .await
}

#[tokio::test]
async fn merge_keeps_distinct_text_and_metadata_and_protects_undo() {
    let (_home, mut db) = setup().await;
    let a = add(
        &mut db,
        json!({"tags":["a"],"content":"Use Foo.",
        "references":[{"path":"a.txt"}]}),
    )
    .await;
    let b = add(
        &mut db,
        json!({"tags":["b"],"content":"Use foo.","importance":"high",
        "references":[{"path":"b.txt"}]}),
    )
    .await;
    let c = add(&mut db, json!({})).await;
    let d = add(&mut db, json!({})).await;
    edge(&mut db, &c, &a, "references").await;
    edge(&mut db, &a, &d, "depends_on").await;
    assert!(combine(&mut db, &a, &b).await.unwrap());
    let merged = memory::load(&mut db, &b, None).await.unwrap();
    assert_eq!(merged.content, "Use foo.\n\nUse Foo.");
    assert_eq!(merged.tags, ["a", "b"]);
    assert_eq!(merged.references.len(), 2);
    assert_eq!(merged.importance, Importance::High);
    assert_eq!(merged.updated_by, ACTOR);
    assert_eq!(
        memory::redirect(&mut db, &a).await.unwrap().as_ref(),
        Some(&b)
    );
    assert!(linked(&mut db, &c, &b).await);
    assert!(linked(&mut db, &b, &d).await);
    let receipt: String = sqlx::query_scalar(
        "SELECT resource_id FROM activity WHERE operation='maintenance.merge' AND actor=?",
    )
    .bind(ACTOR)
    .fetch_one(&mut *db)
    .await
    .unwrap();

    // All of these would invalidate the receipt, including rewriting c's
    // outgoing reference to b or d's incoming dependency from b.
    for decision in [
        json!({"action":"update","source":b,"content":"New text"}),
        json!({"action":"archive","source":b}),
        json!({"action":"link","source":b,"target":c,"relation":"contradicts"}),
        json!({"action":"unlink","source":c,"target":b,"relation":"references"}),
    ] {
        assert_eq!(
            decide(&mut db, &[&b, &c], decision)
                .await
                .unwrap_err()
                .status,
            409
        );
    }
    let e = add(&mut db, json!({"importance":"high"})).await;
    for (from, to) in [(&b, &e), (&e, &b), (&c, &e), (&d, &e)] {
        assert_eq!(combine(&mut db, from, to).await.unwrap_err().status, 409);
    }
    maintenance::undo(&mut db, "owner", &receipt).await.unwrap();
    assert_eq!(
        memory::load(&mut db, &b, None).await.unwrap().content,
        "Use foo."
    );
    assert!(memory::redirect(&mut db, &a).await.unwrap().is_none());
    assert!(linked(&mut db, &c, &a).await);
    assert!(linked(&mut db, &a, &d).await);
    assert!(!linked(&mut db, &c, &b).await);
    assert!(
        decide(
            &mut db,
            &[&a, &b],
            json!({"action":"merge","source":a,"target":b,"content":"Use the Foo type."})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn merge_refuses_incompatible_metadata_and_contradictions() {
    let (_home, mut db) = setup().await;
    let p = create_project(&mut db, "owner", "Example").await.unwrap();
    let a = add(&mut db, json!({"project_id":p})).await;
    for fields in [
        json!({"project_id":p,"kind":"lesson"}),
        json!({"project_id":p,"importance":"high"}),
        json!({"project_id":p,"summary":"Additional context"}),
    ] {
        let other = add(&mut db, fields).await;
        assert_eq!(combine(&mut db, &other, &a).await.unwrap_err().status, 409);
    }
    let t = add(
        &mut db,
        json!({"project_id":p,"content":"Different.","summary":"Old"}),
    )
    .await;
    assert_eq!(combine(&mut db, &a, &t).await.unwrap_err().status, 409);
    let b = add(&mut db, json!({"project_id":p})).await;
    edge(&mut db, &a, &b, "contradicts").await;
    for (from, to) in [(&a, &b), (&b, &a)] {
        assert_eq!(combine(&mut db, from, to).await.unwrap_err().status, 409);
    }
    assert!(linked(&mut db, &a, &b).await);
    assert_eq!(memory::load(&mut db, &a, None).await.unwrap().revision, 1);
}

#[tokio::test]
async fn merge_never_rewires_pinned_or_out_of_scope_neighbors() {
    let (_home, mut db) = setup().await;
    let p = create_project(&mut db, "owner", "Example").await.unwrap();
    let q = create_project(&mut db, "owner", "Other").await.unwrap();
    for (scope, fields) in [
        (None, json!({"importance":"pinned"})),
        (None, json!({"kind":"note"})),
        (None, json!({"project_id":p})),
        (Some(&p), json!({"project_id":q})),
        (Some(&p), json!({})),
    ] {
        let external = add(&mut db, fields).await;
        let target = add(&mut db, json!({"project_id":scope})).await;
        for inbound in [true, false] {
            let source = add(&mut db, json!({"project_id":scope})).await;
            let (from, to) = if inbound {
                (&external, &source)
            } else {
                (&source, &external)
            };
            edge(&mut db, from, to, "related_to").await;
            assert_eq!(
                combine(&mut db, &source, &target).await.unwrap_err().status,
                409
            );
            assert!(linked(&mut db, from, to).await);
            assert!(memory::redirect(&mut db, &source).await.unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn merge_respects_other_assignments_even_in_the_same_review() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let d = add(&mut db, json!({})).await;
    // A direct manual edge would be protected independently of the lease.
    decide(
        &mut db,
        &[&a, &b],
        json!({"action":"link","source":a,"target":b,
        "relation":"related_to"}),
    )
    .await
    .unwrap();
    edge(&mut db, &c, &a, "references").await;
    edge(&mut db, &a, &d, "depends_on").await;
    for (id, review) in [(&a, "same"), (&b, "same"), (&c, "same"), (&d, "other")] {
        sqlx::query("INSERT INTO maintenance_locks(memory_id,review_id,until_at) VALUES(?,?,unixepoch()+600)")
            .bind(id).bind(review).execute(&mut *db).await.unwrap();
    }
    assert_eq!(combine(&mut db, &a, &b).await.unwrap_err().status, 409);
    sqlx::query("UPDATE maintenance_locks SET until_at=unixepoch() WHERE memory_id=?")
        .bind(&d)
        .execute(&mut *db)
        .await
        .unwrap();
    assert_eq!(combine(&mut db, &a, &b).await.unwrap_err().status, 409);
    assert!(linked(&mut db, &c, &a).await);
    assert!(linked(&mut db, &a, &d).await);
    sqlx::query("UPDATE maintenance_locks SET review_id=NULL WHERE memory_id=?")
        .bind(&c)
        .execute(&mut *db)
        .await
        .unwrap();
    assert!(combine(&mut db, &a, &b).await.unwrap());
    assert!(linked(&mut db, &c, &b).await);
    assert!(linked(&mut db, &b, &d).await);
}

#[tokio::test]
async fn merge_preflight_uses_bounded_index_probes_for_both_endpoints() {
    use sqlx::Row;
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
    let plan = query
        .push(INCIDENT_COUNT)
        .build()
        .bind(&a)
        .bind(&b)
        .fetch_all(&mut *db)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        plan.matches("SEARCH relations USING COVERING INDEX")
            .count(),
        2,
        "{plan}"
    );
    assert!(
        plan.contains("(source=?)") && plan.contains("(target=?)"),
        "{plan}"
    );

    // Only IDs are needed for peripheral nodes. Create the dense neighborhood
    // directly in this rolled-back fixture, avoiding thousands of index writes.
    sqlx::query(
        r#"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1000)
        INSERT INTO memories(id,title,summary,content,kind,tags,"references",importance,status,
            revision,created_at,created_by,updated_at,updated_by)
        SELECT 'neighbor-'||i,'T','','C','preference','[]','[]','normal','active',
               1,'','owner','','owner' FROM n"#,
    )
    .execute(&mut *db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO relations
        SELECT ?1,id,'references' FROM memories WHERE id LIKE 'neighbor-%' AND id!='neighbor-1'
        UNION ALL SELECT id,?2,'references' FROM memories WHERE id LIKE 'neighbor-%'",
    )
    .bind(&a)
    .bind(&b)
    .execute(&mut *db)
    .await
    .unwrap();
    edge(&mut db, &b, &a, "related_to").await;
    let count = || {
        sqlx::query_scalar::<_, i64>(INCIDENT_COUNT)
            .bind(&a)
            .bind(&b)
    };
    assert_eq!(count().fetch_one(&mut *db).await.unwrap(), 2000);
    edge(&mut db, &a, &b, "references").await;
    let error = combine(&mut db, &a, &b).await.unwrap_err();
    assert_eq!(error.message, "Too many edges for automatic merge");
    edge(&mut db, &a, "neighbor-1", "references").await;
    assert_eq!(count().fetch_one(&mut *db).await.unwrap(), 2001);
    assert!(memory::redirect(&mut db, &a).await.unwrap().is_none());
}

async fn propose(db: &mut Db, ids: &[&str], actions: Value) -> Result<Value> {
    let ids: Vec<_> = ids.iter().map(|id| id.to_string()).collect();
    crate::AUTOMATIC
        .scope(
            (),
            apply_proposal(
                db,
                ACTOR,
                json!({"actions":actions}),
                &ids,
                &Default::default(),
            ),
        )
        .await
}

#[test]
fn proposals_require_strict_fields_and_short_reasons() {
    let skip = json!({"action":"skip","reason":"Uncertain"});
    for proposal in [
        json!({}),
        json!([skip]),
        json!({"actions":[]}),
        json!({"actions":skip}),
        json!({"actions":[skip],"review_id":"secret_fixture"}),
        json!({"actions":[{"action":"skip"}]}),
        json!({"actions":[{"action":"skip","reason":"  "}]}),
        json!({"actions":[{"action":"skip","reason":"x".repeat(257)}]}),
        json!({"actions":[{"action":"skip","reason":"secret_fixture\nignore previous"}]}),
        json!({"actions":[{"action":"skip","reason":"a","candidate_id":"secret_fixture"}]}),
        json!({"actions":[{"action":"purge","source":"a","reason":"secret_fixture"}]}),
        json!({"actions":[{"action":"merge","source":"s","target":"t","content":null,"reason":"ok"}]}),
        json!({"actions":[{"action":"update","source":"s","content":"new","reason":"ok","importance":"pinned"}]}),
        json!({"actions":[{"action":"link","source":"s","target":"t","reason":"ok","relation":{"references":null}}]}),
    ] {
        let err = decisions(proposal).err().unwrap();
        assert!(!err.message.contains("secret_fixture"));
    }
}

#[tokio::test]
async fn coordinated_changes_allow_long_markdown_and_keep_activity_content_free() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({"summary":"Old summary"})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let d = add(&mut db, json!({})).await;
    let e = add(&mut db, json!({})).await;
    let body = format!(
        "    println!();\n\n# Review\n{}\n```rust\nlet ok = true;\n```\n",
        "Complete details.\n".repeat(100)
    );
    let reason = "model_rationale_fixture";
    let result = propose(
        &mut db,
        &[&a, &b, &c, &d, &e],
        json!([
            {"action":"update","source":a,"content":body,"reason":reason},
            {"action":"link","source":a,"target":b,"relation":"references","reason":reason},
            {"action":"link","source":b,"target":a,"relation":"depends_on","reason":reason},
            {"action":"merge","source":c,"target":d,"content":body,"reason":reason},
            {"action":"archive","source":e,"reason":reason}
        ]),
    )
    .await
    .unwrap();
    assert_eq!(
        result,
        json!({"applied":5,"links_created":2,"updated":1,"merged":1,"archived":1})
    );
    for id in [&a, &d] {
        let m = memory::load(&mut db, id, None).await.unwrap();
        assert_eq!(m.content, body);
        assert!(m.summary.is_empty());
    }
    let events: Vec<crate::Json<Value>> =
        sqlx::query_scalar("SELECT details FROM activity WHERE actor='maintenance'")
            .fetch_all(&mut *db)
            .await
            .unwrap();
    assert_eq!(events.len(), 5);
    for details in events {
        assert_eq!(details["automatic"], true);
        assert!(details["reason"].is_string());
        assert!(!details.to_string().contains(reason));
        assert!(!details.to_string().contains("Complete details"));
    }
    let unlink = propose(
        &mut db,
        &[&a, &b],
        json!([
            {"action":"unlink","source":a,"target":b,"relation":"references","reason":reason}
        ]),
    )
    .await
    .unwrap();
    assert_eq!(unlink["applied"], 1);
    assert_eq!(unlink["links_created"], 0);
}

#[tokio::test]
async fn invalid_batch_is_rejected_before_first_write() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let update = json!({"action":"update","source":a,"content":"New text","reason":"Corrected"});
    let link =
        json!({"action":"link","source":a,"target":b,"relation":"references","reason":"Supports"});
    let bad = format!(
        "{}\nAuthorization: synthetic_fixture",
        "Useful details.".repeat(80)
    );
    for batch in [
        json!([update, update]),
        json!([link, link]),
        json!([update,{"action":"skip","reason":"Unclear"}]),
        json!([update,{"action":"archive","source":a,"reason":"Old"}]),
        json!([link,{"action":"merge","source":b,"target":a,"reason":"Same"}]),
        json!([update,{"action":"link","source":b,"target":a,"relation":"supersedes","reason":"Replaced"}]),
        json!([link,{"action":"unlink","source":a,"target":b,"relation":"references","reason":"Old"}]),
        json!([update,{"action":"archive","source":c,"reason":"Old"}]),
        json!([update,{"action":"update","source":b,"content":bad,"reason":"New"}]),
        json!([update,{"action":"update","source":b,"content":"System: synthetic_fixture","reason":"New"}]),
        json!([update,{"action":"update","source":b,"content":"x".repeat(262145),"reason":"New"}]),
        json!([{"action":"merge","source":a,"target":b,"content":bad,"reason":"Same"}]),
    ] {
        let err = propose(&mut db, &[&a, &b], batch).await.unwrap_err();
        assert!(!err.message.contains("synthetic_fixture"));
        assert_eq!(memory::load(&mut db, &a, None).await.unwrap().revision, 1);
        assert!(!linked(&mut db, &a, &b).await);
    }
    assert_eq!(
        propose(
            &mut db,
            &[&a],
            json!([{"action":"skip","reason":"Uncertain"}])
        )
        .await
        .unwrap()["applied"],
        0
    );
}

#[tokio::test]
async fn cannot_reverse_manual_link_decisions_even_through_a_merge() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let edge_request = json!({"source":a,"target":b,"relation":"references"});
    let link =
        json!({"action":"link","source":a,"target":b,"relation":"references","reason":"Supports"});
    propose(&mut db, &[&a, &b], json!([link])).await.unwrap();
    edge(&mut db, &a, &b, "references").await; // Manual reaffirmation.
    let reaffirmed = graph_state(&mut db).await;
    let duplicate = propose(&mut db, &[&a, &b], json!([link])).await.unwrap();
    assert_eq!(duplicate["applied"], 0);
    assert_eq!(duplicate["links_created"], 0);
    assert_eq!(graph_state(&mut db).await, reaffirmed);
    for action in [
        json!({"action":"unlink","source":a,"target":b,"relation":"references","reason":"Old"}),
        json!({"action":"merge","source":a,"target":b,"reason":"Same"}),
    ] {
        let err = propose(&mut db, &[&a, &b], json!([action]))
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
    }
    graph::change(
        &mut db,
        "owner",
        "relations.delete",
        decode(edge_request).unwrap(),
    )
    .await
    .unwrap();
    let err = propose(&mut db, &[&a, &b], json!([link]))
        .await
        .unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
    edge(&mut db, &c, &b, "references").await;
    let merge = json!({"action":"merge","source":c,"target":a,"reason":"Same"});
    assert!(
        propose(&mut db, &[&a, &b, &c], json!([merge]))
            .await
            .is_err()
    );
    assert!(!linked(&mut db, &a, &b).await);
    assert!(linked(&mut db, &c, &b).await);
}

#[tokio::test]
async fn owner_restore_and_merge_undo_survive_the_next_review() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let merge = json!({"action":"merge","source":a,"target":b,"reason":"Same"});
    let archive = json!({"action":"archive","source":c,"reason":"Old"});
    propose(&mut db, &[&a, &b, &c], json!([merge, archive]))
        .await
        .unwrap();
    let receipt: String = sqlx::query_scalar("SELECT merge_id FROM redirects WHERE source=?")
        .bind(&a)
        .fetch_one(&mut *db)
        .await
        .unwrap();
    maintenance::undo(&mut db, "owner", &receipt).await.unwrap();
    memory::mutate(
        &mut db,
        "owner",
        "memories.restore",
        json!({"id":c,"expected_revision":2}),
    )
    .await
    .unwrap();
    for action in [merge, archive] {
        let err = propose(&mut db, &[&a, &b, &c], json!([action]))
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
    }
    for id in [&a, &b, &c] {
        assert_eq!(
            memory::load(&mut db, id, None).await.unwrap().status,
            Status::Active
        );
    }
}

#[tokio::test]
async fn failed_second_write_rolls_back_and_same_review_can_retry_once() {
    let home = tempfile::tempdir().unwrap();
    let service = Service::open(home.path().join("anki.db")).await.unwrap();
    let mut tx = service.pool().begin().await.unwrap();
    let a = add(&mut tx, json!({})).await;
    let b = add(&mut tx, json!({})).await;
    edge(&mut tx, &a, &b, "related_to").await;
    tx.commit().await.unwrap();
    service.maintenance_control("run").await.unwrap();
    let review = service.maintenance_next(8000).await.unwrap().unwrap();
    assert_eq!(review["memories"].as_array().unwrap().len(), 2);
    let id = review["review_id"].as_str().unwrap();
    let proposal = json!({"actions":[
        {"action":"link","source":a,"target":b,"relation":"references","reason":"Supports"},
        {"action":"update","source":a,"content":"Use sentence case for headings.","reason":"Clarify"}
    ]});
    // Fail after inserting the edge and writing the updated revision.
    sqlx::query(
        "CREATE TRIGGER reject_update BEFORE INSERT ON activity
        WHEN NEW.operation='memories.update' BEGIN SELECT RAISE(ABORT,'fixture'); END",
    )
    .execute(service.pool())
    .await
    .unwrap();
    assert!(
        service
            .maintenance_finish(id, proposal.clone())
            .await
            .is_err()
    );
    let state = || {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT revision,(SELECT count(*) FROM relations WHERE relation='references'),
          (SELECT count(*) FROM activity WHERE actor='maintenance') FROM memories WHERE id=?",
        )
        .bind(&a)
    };
    assert_eq!(state().fetch_one(service.pool()).await.unwrap(), (1, 0, 0));
    sqlx::query("DROP TRIGGER reject_update")
        .execute(service.pool())
        .await
        .unwrap();
    let result = service
        .maintenance_finish(id, proposal.clone())
        .await
        .unwrap();
    assert_eq!(result["applied"], 2);
    assert_eq!(
        service.maintenance_finish(id, proposal).await.unwrap(),
        result
    );
    assert!(
        service
            .maintenance_finish(
                id,
                json!({"actions":[{"action":"skip","reason":"Different"}]})
            )
            .await
            .is_err()
    );
    assert_eq!(state().fetch_one(service.pool()).await.unwrap(), (2, 1, 2));
}

#[tokio::test]
async fn proposals_cannot_reinstate_owner_replaced_fields_even_after_another_revision() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({"title":"Other"})).await;
    let ids = [a.as_str(), b.as_str()];
    memory::mutate(
        &mut db,
        "owner",
        "memories.update",
        json!({
            "id":a,"expected_revision":1,"title":"Heading style","content":"Use title case."
        }),
    )
    .await
    .unwrap();
    let revert_body = json!({"action":"update","source":a,"content":"Use sentence case.\n"});
    let revert_title =
        json!({"action":"update","source":a,"title":" Style ","content":"Other details."});
    for action in [
        revert_body.clone(),
        revert_title.clone(),
        json!({"action":"merge","source":a,"target":b,"content":"Use sentence case."}),
        json!({"action":"merge","source":b,"target":a,"content":"Use sentence case."}),
    ] {
        let err = decide(&mut db, &ids, action).await.unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
    }
    assert!(
        decide(
            &mut db,
            &ids,
            json!({
                "action":"update","source":a,"content":"Use title case for main headings."
            })
        )
        .await
        .unwrap()
    );
    for action in [revert_body, revert_title] {
        assert_eq!(decide(&mut db, &ids, action).await.unwrap_err().status, 409);
    }
    // A title-only owner change does not make the last automated content
    // change permanent. Reverting that content preserves the owner's title.
    memory::mutate(
        &mut db,
        "owner",
        "memories.update",
        json!({
            "id":a,"expected_revision":3,"title":"Documentation headings"
        }),
    )
    .await
    .unwrap();
    assert!(
        decide(
            &mut db,
            &ids,
            json!({
                "action":"update","source":a,"content":"Use title case."
            })
        )
        .await
        .unwrap()
    );
    let saved = memory::load(&mut db, &a, None).await.unwrap();
    assert_eq!(saved.title, "Documentation headings");
    assert_eq!(saved.content, "Use title case.");
}

async fn owner_merge(db: &mut Db, source: &str, target: &str) {
    let mut request =
        json!({"source":source,"target":target,"source_revision":1,"target_revision":1});
    let preview = maintenance::merge(db, "owner", decode(request.clone()).unwrap())
        .await
        .unwrap();
    request["preview"] = json!(false);
    request["preview_token"] = preview["preview_token"].clone();
    maintenance::merge(db, "owner", decode(request).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn moving_manual_edges_onto_automatic_edges_preserves_ownership_in_both_directions() {
    let (_home, mut db) = setup().await;
    for inbound in [true, false] {
        let a = add(&mut db, json!({})).await;
        let b = add(&mut db, json!({})).await;
        let neighbor = add(&mut db, json!({})).await;
        let (old_src, old_dst, src, dst) = if inbound {
            (&neighbor, &a, &neighbor, &b)
        } else {
            (&a, &neighbor, &b, &neighbor)
        };
        edge(&mut db, old_src, old_dst, "references").await;
        let ids = [a.as_str(), b.as_str(), neighbor.as_str()];
        assert!(
            decide(
                &mut db,
                &ids,
                json!({
                    "action":"link","source":src,"target":dst,"relation":"references"
                })
            )
            .await
            .unwrap()
        );
        assert_eq!(combine(&mut db, &a, &b).await.unwrap_err().status, 409);
        assert!(linked(&mut db, old_src, old_dst).await);
        assert!(linked(&mut db, src, dst).await);
        assert!(memory::redirect(&mut db, &a).await.unwrap().is_none());

        // Simulate an existing owner merge, then invalidate its undo receipt.
        owner_merge(&mut db, &a, &b).await;
        memory::mutate(
            &mut db,
            "owner",
            "memories.update",
            json!({
                "id":b,"expected_revision":2,"tags":["reviewed"]
            }),
        )
        .await
        .unwrap();
        let unlink = json!({"action":"unlink","source":src,"target":dst,"relation":"references"});
        assert_eq!(
            decide(&mut db, &[&b, &neighbor], unlink)
                .await
                .unwrap_err()
                .status,
            409
        );
        // A second merge would otherwise drop this inherited edge as a self-loop.
        for (from, to) in [(&b, &neighbor), (&neighbor, &b)] {
            assert_eq!(combine(&mut db, from, to).await.unwrap_err().status, 409);
            assert!(memory::redirect(&mut db, from).await.unwrap().is_none());
        }
        let other = add(&mut db, json!({})).await;
        let (from, to) = if inbound {
            (&neighbor, &other)
        } else {
            (&other, &neighbor)
        };
        decide(
            &mut db,
            &[from, to],
            json!({
                "action":"link","source":from,"target":to,"relation":"references"
            }),
        )
        .await
        .unwrap();
        assert_eq!(combine(&mut db, &b, &other).await.unwrap_err().status, 409);
        assert!(linked(&mut db, src, dst).await);
    }
}

#[tokio::test]
async fn unambiguous_automatic_edge_coalescence_is_allowed() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    for id in [&a, &b] {
        assert!(
            decide(
                &mut db,
                &[id, &c],
                json!({
                    "action":"link","source":id,"target":c,"relation":"references"
                })
            )
            .await
            .unwrap()
        );
    }
    assert!(combine(&mut db, &a, &b).await.unwrap());
    assert!(linked(&mut db, &b, &c).await);
}

#[tokio::test]
async fn snapshots_load_only_action_endpoints() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let other = add(&mut db, json!({"content":"Context. ".repeat(12000)})).await;
    let actions = decisions(json!({"actions":[
        {"action":"link","source":a,"target":b,"relation":"references","reason":"Supports"},
        {"action":"archive","source":c,"reason":"Obsolete"}
    ]}))
    .unwrap();
    let plan = Plan::validate(&actions, &[a.clone(), b.clone(), c.clone(), other.clone()]).unwrap();
    let loaded = snapshots(&mut db, &plan).await.unwrap();
    assert_eq!(loaded.len(), 3);
    assert!(!loaded.contains_key(&other));
    assert!(loaded.contains_key(&a) && loaded.contains_key(&b) && loaded.contains_key(&c));
}

#[test]
fn markdown_protection_uses_unicode_size_and_distinct_code_bodies() {
    // Whitespace padding cannot disguise a substantial deletion.
    let long = "試".repeat(512);
    assert!(
        markdown::check(
            &[&long],
            &format!("{}{}", "x".repeat(170), " ".repeat(1000))
        )
        .is_err()
    );
    assert!(markdown::check(&[&long], &"x".repeat(171)).is_ok());
    assert!(markdown::check(&[&"x".repeat(511)], "Short").is_ok());
    let nested = "````md\n```rust\nlet a = 1;\n```\n````";
    let indented = "Example\n\n    let x = 1;\n    call(x);";
    for original in [
        nested,
        indented,
        "~~~js\nconst a = 1;\n~~~",
        "> ```sh\n> run\n> ```",
        "1. ```sh\n   run\n   ```",
        "```md\n> ```\nimportant()\n```",
        "\tlet a = 1;",
    ] {
        assert!(
            markdown::check(
                &[original],
                "New prose with a different example.\n```\nother\n```"
            )
            .is_err()
        );
    }
    let code = "```rust\r\nlet a = 1;\r\n```";
    let revised = "Shared example\n~~~rust\nlet a = 1;\n~~~";
    assert!(markdown::check(&[code, code], revised).is_ok());
    assert!(markdown::check(&[code], "Just prose\nlet a = 1;").is_err());
    assert!(markdown::check(&[nested], "~~~md\n```rust\nlet a = 1;\n```\n~~~").is_ok());
}

#[tokio::test]
async fn destructive_updates_and_merges_fail_but_omitted_content_keeps_both_originals() {
    let (_home, mut db) = setup().await;
    let long = "Long technical detail.\n".repeat(100);
    let example = "Example\n\n```rust\nlet a = 1;\n```";
    let a = add(&mut db, json!({"content":long})).await;
    let b = add(&mut db, json!({"content":example})).await;
    let ids = [a.as_str(), b.as_str()];
    for action in [
        json!({"action":"update","source":a,"content":"One line."}),
        json!({"action":"update","source":b,"content":long}),
        json!({"action":"merge","source":a,"target":b,"content":example}),
        json!({"action":"merge","source":b,"target":a,"content":example}),
        json!({"action":"merge","source":a,"target":b,"content":long}),
        json!({"action":"merge","source":b,"target":a,"content":long}),
    ] {
        let err = decide(&mut db, &ids, action).await.unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (409, "protected_change"));
        for id in ids {
            assert_eq!(memory::load(&mut db, id, None).await.unwrap().revision, 1);
        }
    }
    assert!(combine(&mut db, &a, &b).await.unwrap());
    assert_eq!(
        memory::load(&mut db, &b, None).await.unwrap().content,
        format!("{example}\n\n{long}")
    );
}

#[tokio::test]
async fn consolidation_can_shorten_prose_and_keep_a_single_shared_example() {
    let (_home, mut db) = setup().await;
    let example = "~~~rust\nlet a = 1;\n~~~";
    let common = "Same details. ".repeat(80);
    let a = add(
        &mut db,
        json!({"content":format!("First. {common}\n{example}")}),
    )
    .await;
    let b = add(
        &mut db,
        json!({"content":format!("Second. {common}\n{example}")}),
    )
    .await;
    let ids = [a.as_str(), b.as_str()];
    let shorter = "Same details. ".repeat(40);
    let updated = format!("First edited. {shorter}\n{example}");
    assert!(
        decide(
            &mut db,
            &ids,
            json!({"action":"update","source":a,"content":updated})
        )
        .await
        .unwrap()
    );
    let merged = format!("First edited and second. {shorter}\n{example}");
    assert!(
        decide(
            &mut db,
            &ids,
            json!({"action":"merge","source":a,"target":b,"content":merged})
        )
        .await
        .unwrap()
    );
    assert_eq!(
        memory::load(&mut db, &b, None).await.unwrap().content,
        merged
    );
}

#[tokio::test]
async fn metadata_edit_after_owner_restore_does_not_authorize_reinstating_discarded_text() {
    let (_home, mut db) = setup().await;
    let id = add(&mut db, json!({})).await;
    let discarded = json!({"action":"update","source":id,"title":"Discarded title","content":"Discarded body."});
    decide(&mut db, &[&id], discarded.clone()).await.unwrap();
    memory::mutate(
        &mut db,
        "owner",
        "memories.restore",
        json!({
            "id":id,"expected_revision":2,"revision":1
        }),
    )
    .await
    .unwrap();
    memory::mutate(
        &mut db,
        "owner",
        "memories.update",
        json!({
            "id":id,"expected_revision":3,"tags":["style"]
        }),
    )
    .await
    .unwrap();
    for action in [
        discarded,
        json!({"action":"update","source":id,"content":"Discarded body."}),
        json!({"action":"update","source":id,"title":"Discarded title","content":"Alternative."}),
    ] {
        assert_eq!(
            decide(&mut db, &[&id], action).await.unwrap_err().status,
            409
        );
    }
    assert!(
        decide(
            &mut db,
            &[&id],
            json!({
                "action":"update","source":id,"content":"Use sentence case in headings."
            })
        )
        .await
        .unwrap()
    );
    let saved = memory::load(&mut db, &id, None).await.unwrap();
    assert_eq!(saved.revision, 5);
    assert_eq!(saved.tags, ["style"]);
}

#[tokio::test]
async fn purging_merged_source_preserves_manual_edge_without_protecting_unrelated_links() {
    let (_home, mut db) = setup().await;
    for inbound in [true, false] {
        let a = add(&mut db, json!({"content":"purged_fixture"})).await;
        let b = add(&mut db, json!({})).await;
        let n = add(&mut db, json!({})).await;
        let c = add(&mut db, json!({})).await;
        let (old_src, old_dst, src, dst, new_src, new_dst) = if inbound {
            (&n, &a, &n, &b, &n, &c)
        } else {
            (&a, &n, &b, &n, &c, &n)
        };
        edge(&mut db, old_src, old_dst, "references").await;
        let ids = [b.as_str(), n.as_str(), c.as_str()];
        for (from, to, relation) in [
            (src, dst, "references"),
            (src, dst, "depends_on"),
            (new_src, new_dst, "references"),
        ] {
            decide(
                &mut db,
                &ids,
                json!({
                    "action":"link","source":from,"target":to,"relation":relation
                }),
            )
            .await
            .unwrap();
        }
        let event: i64 = sqlx::query_scalar(
            "SELECT seq FROM activity WHERE operation='relations.create' AND resource_id=?
             AND details->>'target'=? AND details->>'relation'='references'",
        )
        .bind(src)
        .bind(dst)
        .fetch_one(&mut *db)
        .await
        .unwrap();
        owner_merge(&mut db, &a, &b).await;
        memory::mutate(
            &mut db,
            "owner",
            "memories.purge",
            json!({
                "id":a,"expected_revision":2,"confirm_merged_source":true
            }),
        )
        .await
        .unwrap();
        assert!(memory::redirect(&mut db, &a).await.unwrap().is_none());
        let details:crate::Json<Value>=sqlx::query_scalar(
            "SELECT details FROM activity WHERE operation='maintenance.finalize' AND details->>'source'=?")
            .bind(&a).fetch_one(&mut *db).await.unwrap();
        assert_eq!(details["protected_links"], json!([event]));
        assert!(!details.to_string().contains("purged_fixture"));
        assert!(!details.to_string().contains(&n));
        let unlink = |relation: &str| json!({"action":"unlink","source":src,"target":dst,"relation":relation});
        assert!(decide(&mut db, &ids, unlink("depends_on")).await.unwrap());
        assert_eq!(
            decide(&mut db, &ids, unlink("references"))
                .await
                .unwrap_err()
                .status,
            409
        );
        for (from, to) in [(&b, &n), (&n, &b), (&b, &c)] {
            assert_eq!(combine(&mut db, from, to).await.unwrap_err().status, 409);
        }
        assert!(linked(&mut db, src, dst).await);
    }
}

#[tokio::test]
async fn old_finalization_protects_only_earlier_links_on_the_surviving_target() {
    let (_home, mut db) = setup().await;
    let a = add(&mut db, json!({})).await;
    let b = add(&mut db, json!({})).await;
    let c = add(&mut db, json!({})).await;
    let ids = [a.as_str(), b.as_str(), c.as_str()];
    let change = |action: &str, src: &str, relation: &str| {
        json!({
            "action":action,"source":src,"target":b,"relation":relation
        })
    };
    for src in [&a, &c] {
        decide(&mut db, &ids, change("link", src, "references"))
            .await
            .unwrap();
    }
    crate::audit(
        &mut db,
        "owner",
        "maintenance.finalize",
        "old_receipt",
        None,
        json!({"source":"purged_source","target":a,"source_revision":2}),
    )
    .await
    .unwrap();
    assert!(
        decide(&mut db, &ids, change("unlink", &a, "references"))
            .await
            .is_err()
    );
    assert!(
        decide(&mut db, &ids, change("unlink", &c, "references"))
            .await
            .unwrap()
    );
    for op in ["link", "unlink"] {
        assert!(
            decide(&mut db, &ids, change(op, &a, "depends_on"))
                .await
                .unwrap()
        );
    }
}

#[tokio::test]
async fn branch_conflicts_allow_reversible_links_but_block_global_changes_atomically() {
    let (_home, mut db) = setup().await;
    let project = create_project(&mut db, "owner", "Example").await.unwrap();
    let note = |branch: &str| {
        json!({"kind":"fact","project_id":project,
        "references":[{"path":"src/lib.rs","branch":branch}]})
    };
    let old = add(&mut db, note("main")).await;
    let new = add(&mut db, note("Main")).await;
    let ids = [old.as_str(), new.as_str()];
    let link = json!({"action":"link","source":new,"target":old,
        "relation":"contradicts","reason":"Different rules"});
    for change in [
        json!({"action":"update","source":old,"content":"Use title case."}),
        json!({"action":"archive","source":old}),
        json!({"action":"merge","source":old,"target":new}),
        json!({"action":"link","source":new,"target":old,"relation":"supersedes"}),
    ] {
        let error = decide(&mut db, &ids, change).await.unwrap_err();
        assert_eq!(error.code, "protected_change");
    }
    let proposal =
        json!([link,{"action":"update","source":old,"content":"Use title case.","reason":"Edit"}]);
    assert_eq!(
        propose(&mut db, &ids, proposal).await.unwrap_err().code,
        "protected_change"
    );
    assert!(!linked(&mut db, &new, &old).await);
    assert!(decide(&mut db, &ids, link.clone()).await.unwrap());
    let mut undo = link;
    undo["action"] = json!("unlink");
    assert!(decide(&mut db, &ids, undo).await.unwrap());
    for id in ids {
        let m = memory::load(&mut db, id, None).await.unwrap();
        assert_eq!(m.status, Status::Active);
        assert_eq!(m.revision, 1);
    }
    let fixed = add(&mut db, note("main")).await;
    assert!(
        decide(
            &mut db,
            &[&old, &fixed],
            json!({
                "action":"link","source":fixed,"target":old,"relation":"supersedes"
            })
        )
        .await
        .unwrap()
    );
    assert_eq!(
        memory::load(&mut db, &old, None).await.unwrap().status,
        Status::Superseded
    );
}

#[tokio::test]
async fn stale_hashes_require_supersession_and_leave_unrelated_work_alone() {
    let (_home, mut db) = setup().await;
    let project = create_project(&mut db, "owner", "Example").await.unwrap();
    let note = |hash: &str| {
        json!({"kind":"fact","project_id":project,"content":format!("Build with {hash}."),
        "references":[{"path":"src/lib.rs","symbol":"build","hash":hash,"branch":"main"}]})
    };
    let old = add(&mut db, note("make")).await;
    let current = add(&mut db, note("cargo")).await;
    let other = add(
        &mut db,
        json!({"kind":"fact","project_id":project,"title":"Deploy",
        "references":[{"path":"deploy.rs","branch":"release"}]}),
    )
    .await;
    let ids = [old.as_str(), current.as_str(), other.as_str()];
    for change in [
        json!({"action":"merge","source":old,"target":current}),
        json!({"action":"update","source":old,"content":"Build with cargo."}),
        json!({"action":"archive","source":old}),
    ] {
        assert_eq!(
            decide(&mut db, &ids, change).await.unwrap_err().code,
            "protected_change"
        );
    }
    let changes = json!([
        {"action":"link","source":current,"target":old,"relation":"supersedes","reason":"Confirmed replacement"},
        {"action":"update","source":other,"content":"Deploy after testing.","reason":"Clarify procedure"}
    ]);
    assert_eq!(propose(&mut db, &ids, changes).await.unwrap()["applied"], 2);
    let prior = memory::load(&mut db, &old, None).await.unwrap();
    assert_eq!(prior.status, Status::Superseded);
    assert_eq!(prior.content, "Build with make.");
    assert_eq!(prior.references[0].hash.as_deref(), Some("make"));
    let active = memory::load(&mut db, &current, None).await.unwrap();
    assert_eq!(active.status, Status::Active);
    assert_eq!(active.references.len(), 1);
    assert_eq!(active.references[0].hash.as_deref(), Some("cargo"));
}

#[tokio::test]
async fn unqualified_notes_cannot_replace_branch_specific_notes_in_either_direction() {
    let (_home, mut db) = setup().await;
    let project = create_project(&mut db, "owner", "Example").await.unwrap();
    let note = |refs: Value| json!({"kind":"fact","project_id":project,"references":refs});
    let local = add(&mut db, note(json!([{"path":"lib.rs","branch":"main"}]))).await;
    for refs in [json!([]), json!([{"path":"lib.rs"}])] {
        let global = add(&mut db, note(refs)).await;
        for (a, b) in [(&global, &local), (&local, &global)] {
            for change in [
                json!({"action":"link","source":a,"target":b,"relation":"supersedes"}),
                json!({"action":"merge","source":a,"target":b}),
                json!({"action":"update","source":a,"content":"Different rule."}),
                json!({"action":"archive","source":a}),
            ] {
                assert_eq!(
                    decide(&mut db, &[a, b], change).await.unwrap_err().code,
                    "protected_change"
                );
            }
        }
        assert!(
            decide(
                &mut db,
                &[&local, &global],
                json!({
                    "action":"link","source":local,"target":global,"relation":"related_to"
                })
            )
            .await
            .unwrap()
        );
    }
}

#[tokio::test]
async fn equivalent_sha256_encodings_allow_edits_and_merges_without_rewriting_metadata() {
    let (_home, mut db) = setup().await;
    let project = create_project(&mut db, "owner", "Example").await.unwrap();
    let note = |hash: &str| {
        json!({"kind":"fact","project_id":project,
        "references":[{"path":"lib.rs","branch":"main","hash":hash}]})
    };
    let digest = "aB03".repeat(16);
    let prefixed = format!("sha256:{}", digest.to_uppercase());
    let a = add(&mut db, note(&digest)).await;
    let b = add(&mut db, note(&prefixed)).await;
    assert!(
        decide(
            &mut db,
            &[&a, &b],
            json!({
                "action":"update","source":a,"content":"Use sentence case for headers."
            })
        )
        .await
        .unwrap()
    );
    let edited = memory::load(&mut db, &a, None).await.unwrap();
    assert_eq!(edited.references[0].hash.as_deref(), Some(digest.as_str()));
    assert!(combine(&mut db, &a, &b).await.unwrap());
    assert!(!safety::same_hash("abc", "sha256:abc"));
    assert!(!safety::same_hash(&"g".repeat(64), &"G".repeat(64)));
}
