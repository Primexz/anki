use anki_application::Service;
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

#[path = "core/projects.rs"]
mod projects;

async fn setup() -> (TempDir, Service) {
    let temp = tempfile::tempdir().unwrap();
    let service = Service::open(temp.path().join("anki.db")).await.unwrap();
    (temp, service)
}
async fn run(s: &Service, op: &str, input: Value) -> Value {
    s.execute("owner", op, input)
        .await
        .unwrap_or_else(|e| panic!("{op}: {e:?}"))
}
fn key() -> String {
    Uuid::now_v7().to_string()
}
fn new(title: &str) -> Value {
    json!({"project_id":null,"title":title,"content":format!("# {title}\n\nBody"),"idempotency_key":key()})
}
async fn create(s: &Service, title: &str) -> Value {
    run(s, "memories.create", new(title)).await["id"].clone()
}
async fn edge(s: &Service, source: &Value, target: &Value, relation: &str) {
    run(
        s,
        "relations.create",
        json!({"source":source,"target":target,"relation":relation}),
    )
    .await;
}

#[tokio::test]
async fn durable_retry_concurrent_revision_restore_purge() {
    let (temp, s) = setup().await;
    for (sql, expected) in [
        ("PRAGMA journal_mode", "wal"),
        ("PRAGMA foreign_keys", "1"),
        ("PRAGMA synchronous", "2"),
        ("PRAGMA busy_timeout", "10000"),
    ] {
        let mut conn = s.pool().acquire().await.unwrap();
        if sql == "PRAGMA journal_mode" {
            assert_eq!(
                sqlx::query_scalar::<_, String>(sql)
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap(),
                expected
            );
        } else {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(sql)
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap()
                    .to_string(),
                expected
            );
        }
    }
    let body = new("velocity");
    let original = run(&s, "memories.create", body.clone()).await;
    let id = &original["id"];
    let other = Service::open(temp.path().join("anki.db")).await.unwrap();
    let patch = json!({"id":id,"expected_revision":1,"content":"evolution"});
    let (a, b) = tokio::join!(
        s.execute("owner", "memories.update", patch.clone()),
        other.execute("agent:test", "memories.update", patch)
    );
    assert!(matches!((&a, &b), (Ok(_), Err(_)) | (Err(_), Ok(_))));
    assert_eq!(a.err().or_else(|| b.err()).unwrap().status, 412);
    other.pool().close().await;
    s.pool().close().await;
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    assert_eq!(original, run(&s, "memories.create", body.clone()).await);
    let mut different = body;
    different["title"] = json!("changed");
    assert_eq!(
        s.execute("owner", "memories.create", different)
            .await
            .unwrap_err()
            .status,
        409
    );
    let archived = run(
        &s,
        "memories.archive",
        json!({"id":id,"expected_revision":2}),
    )
    .await;
    assert_eq!(archived["status"], "archived");
    assert_eq!(
        run(&s, "search", json!({"query":"velocity"})).await["results"],
        json!([])
    );
    let restored = run(
        &s,
        "memories.restore",
        json!({"id":id,"expected_revision":3,"revision":1}),
    )
    .await;
    assert_eq!(restored["revision"], 4);
    assert_eq!(restored["content"], original["content"]);
    assert_eq!(
        run(&s, "recall", json!({"query":"velocity"})).await["results"][0]["id"],
        *id
    );
    assert_eq!(
        run(&s, "memories.revisions", json!({"id":id})).await["revisions"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert!(
        sqlx::query("UPDATE memory_revisions SET snapshot='{}'")
            .execute(s.pool())
            .await
            .is_err()
    );
    let purge = json!({"id":id,"expected_revision":4});
    assert_eq!(
        s.execute("agent", "memories.purge", purge.clone())
            .await
            .unwrap_err()
            .status,
        403
    );
    run(&s, "memories.purge", purge).await;
    for sql in [
        "SELECT count(*) FROM memories",
        "SELECT count(*) FROM memory_revisions",
        "SELECT count(*) FROM search_sections",
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(s.pool())
                .await
                .unwrap(),
            0
        );
    }
    assert_eq!(
        run(&s, "activity", json!({})).await["events"][0]["operation"],
        "memories.purge"
    );
}

#[tokio::test]
async fn scope_pagination_and_validation() {
    let (_temp, s) = setup().await;
    let p = run(&s, "projects.create", json!({"name":"example"})).await["id"].clone();
    let mut item = new("scoped");
    item["project_id"] = p.clone();
    item["tags"] = json!(["#RUST", "rust", " SQL "]);
    item["references"] = json!([{"path":"src/a.rs","symbol":"save","commit":"abc123"}]);
    let memory = run(&s, "memories.create", item).await;
    assert_eq!(memory["tags"], json!(["rust", "sql"]));
    assert_eq!(
        run(&s, "memories.list", json!({})).await["memories"],
        json!([])
    );
    let shared = create(&s, "shared").await;
    let first = run(&s, "memories.list", json!({"project":p,"limit":"1"})).await;
    assert!(first["memories"][0].get("content").is_none());
    let second = run(
        &s,
        "memories.list",
        json!({"project":p,"limit":1,"cursor":first["next_cursor"]}),
    )
    .await;
    assert_ne!(first["memories"][0]["id"], second["memories"][0]["id"]);
    assert!(second["next_cursor"].is_null());
    assert_eq!(
        run(
            &s,
            "memories.list",
            json!({"all_projects":"true","tag":"RUST"})
        )
        .await["memories"][0]["id"],
        memory["id"]
    );
    edge(&s, &shared, &memory["id"], "references").await;
    assert_eq!(
        run(&s, "activity", json!({})).await["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        run(&s, "activity", json!({"project":p})).await["events"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        run(&s, "activity", json!({"all_projects":"true"})).await["events"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert_eq!(
        run(&s, "graph", json!({"root":shared})).await["edges"],
        json!([])
    );
    for (field, v) in [
        ("created_by", json!("owner")),
        ("references", json!([{"path":"../private"}])),
        ("content", json!("-----BEGIN PRIVATE KEY-----")),
        ("kind", json!("wrong")),
    ] {
        let mut bad = new("invalid");
        bad[field] = v;
        assert!(
            s.execute("agent:test", "memories.create", bad)
                .await
                .is_err()
        );
    }
    let mut absent = new("invalid");
    absent.as_object_mut().unwrap().remove("project_id");
    assert_eq!(
        s.execute("agent", "memories.create", absent)
            .await
            .unwrap_err()
            .status,
        400
    );
}

#[tokio::test]
async fn transaction_rolls_back_after_indexing() {
    let (_temp, s) = setup().await;
    let id = create(&s, "unchanged").await;
    sqlx::query("CREATE TRIGGER reject_action BEFORE INSERT ON activity BEGIN SELECT RAISE(ABORT,'test failure'); END")
        .execute(s.pool()).await.unwrap();
    assert!(
        s.execute(
            "owner",
            "memories.update",
            json!({"id":id,"expected_revision":1,"title":"replaced"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        run(&s, "memories.get", json!({"id":id})).await["revision"],
        1
    );
    assert_eq!(
        run(&s, "search", json!({"query":"replaced"})).await["results"],
        json!([])
    );
    assert_eq!(
        run(&s, "search", json!({"query":"unchanged"})).await["results"][0]["id"],
        id
    );
}

fn preview_request(a: &Value, b: &Value) -> Value {
    json!({"source":a,"target":b,"source_revision":1,"target_revision":1,"preview":true,"idempotency_key":key()})
}
fn apply_request(preview: &Value) -> Value {
    json!({"source":preview["source"],"target":preview["target"],"source_revision":preview["source_revision"],
        "target_revision":preview["target_revision"],"content":preview["content"],"preview_token":preview["preview_token"],
        "preview":false,"idempotency_key":key()})
}
async fn merge(s: &Service, a: &Value, b: &Value) -> Value {
    let preview = run(s, "maintenance.merge", preview_request(a, b)).await;
    apply_request(&preview)
}
#[tokio::test]
async fn merge_preview_replay_after_restart_and_exact_graph_undo() {
    let (temp, s) = setup().await;
    let a = create(&s, "alpha").await;
    let b = create(&s, "beta").await;
    let c = create(&s, "gamma").await;
    edge(&s, &a, &b, "related_to").await;
    edge(&s, &a, &c, "references").await;
    edge(&s, &b, &c, "references").await;
    edge(&s, &c, &a, "depends_on").await;
    let before = run(&s, "graph", json!({})).await;
    let projected = run(&s, "maintenance.merge", preview_request(&a, &b)).await;
    let apply = apply_request(&projected);
    assert_eq!(projected["preview"], true);
    assert_eq!(projected["source_revision"], 1);
    assert_eq!(projected["target_revision"], 1);
    assert_eq!(projected["affected_edges"], 3);
    assert_eq!(run(&s, "graph", json!({})).await, before);
    let receipt = run(&s, "maintenance.merge", apply.clone()).await;
    for id in [&a, &b] {
        assert_eq!(
            s.execute(
                "owner",
                "memories.purge",
                json!({"id":id,"expected_revision":2})
            )
            .await
            .unwrap_err()
            .status,
            409
        );
    }
    assert_eq!(run(&s, "memories.get", json!({"id":a})).await["id"], b);
    assert_eq!(
        run(&s, "graph", json!({"root":b})).await["edges"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    s.pool().close().await;
    let s = Service::open(temp.path().join("anki.db")).await.unwrap();
    let replay = run(&s, "maintenance.merge", apply).await;
    assert!(receipt["id"].is_string());
    assert_eq!(receipt["id"], replay["id"]);
    assert_eq!(receipt, replay);
    let events = run(&s, "activity", json!({})).await;
    let merges: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["operation"] == "maintenance.merge")
        .collect();
    assert_eq!(merges.len(), 1);
    assert_eq!(merges[0]["resource_id"], receipt["id"]);
    run(&s, "maintenance.undo", json!({"id":receipt["id"]})).await;
    assert_eq!(run(&s, "graph", json!({})).await["edges"], before["edges"]);
    for (id, title) in [(a, "alpha"), (b, "beta")] {
        let restored = run(&s, "memories.get", json!({"id":id})).await;
        assert_eq!(restored["title"], title);
        assert_eq!(restored["revision"], 3);
        assert_eq!(restored["status"], "active");
    }
}

#[tokio::test]
async fn supersession_cycles_backlinks_and_depth() {
    let (_temp, s) = setup().await;
    let a = create(&s, "first").await;
    let b = create(&s, "second").await;
    let c = create(&s, "third").await;
    run(&s, "relations.create", supersedes(&a, &b, 1, 1)).await;
    run(&s, "relations.create", supersedes(&b, &c, 2, 1)).await;
    let cycle = supersedes(&c, &a, 2, 1);
    assert_eq!(
        s.execute("owner", "relations.create", cycle)
            .await
            .unwrap_err()
            .status,
        409
    );
    assert_eq!(
        run(&s, "graph", json!({"root":c})).await["nodes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        run(&s, "graph", json!({"root":c,"depth":"2"})).await["nodes"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        run(&s, "graph", json!({"root":c,"depth":2,"limit":1})).await["edges"],
        json!([])
    );
    assert_eq!(
        run(&s, "memories.get", json!({"id":b})).await["status"],
        "superseded"
    );
    run(&s, "relations.delete", supersedes(&a, &b, 1, 2)).await;
    assert_eq!(
        run(&s, "memories.get", json!({"id":b})).await["status"],
        "active"
    );
    run(&s, "memories.purge", json!({"id":b,"expected_revision":3})).await;
    assert_eq!(
        run(&s, "memories.get", json!({"id":c})).await["status"],
        "active"
    );
}

#[tokio::test]
async fn merge_detects_stale_input_and_undo_detects_intervening_changes() {
    for graph in [true, false] {
        let (_temp, s) = setup().await;
        let a = create(&s, "source").await;
        let b = create(&s, "target").await;
        let c = create(&s, "extra").await;
        for revision in ["source_revision", "target_revision"] {
            let mut request = merge(&s, &a, &b).await;
            request[revision] = json!(2);
            assert_eq!(
                s.execute("owner", "maintenance.merge", request.clone())
                    .await
                    .unwrap_err()
                    .status,
                412
            );
            request.as_object_mut().unwrap().remove(revision);
            assert_eq!(
                s.execute("owner", "maintenance.merge", request)
                    .await
                    .unwrap_err()
                    .status,
                400
            );
        }
        let result = run(&s, "maintenance.merge", merge(&s, &a, &b).await).await;
        if graph {
            edge(&s, &c, &b, "related_to").await;
            run(
                &s,
                "relations.delete",
                json!({"source":c,"target":b,"relation":"related_to"}),
            )
            .await;
        } else {
            run(
                &s,
                "memories.update",
                json!({"id":b,"expected_revision":2,"title":"new"}),
            )
            .await;
        }
        let err = s
            .execute("owner", "maintenance.undo", json!({"id":result["id"]}))
            .await
            .unwrap_err();
        assert_eq!(err.status, if graph { 409 } else { 412 });
        assert_eq!(run(&s, "memories.get", json!({"id":a})).await["id"], b);
    }
}

#[tokio::test]
async fn deterministic_review_is_read_only() {
    let (_temp, s) = setup().await;
    let a = create(&s, "title").await;
    let b = create(&s, "TITLE").await;
    let c = create(&s, "other").await;
    edge(&s, &a, &b, "contradicts").await;
    sqlx::query("UPDATE memories SET updated_at='2000-01-01T00:00:00Z' WHERE id=?")
        .bind(c.as_str().unwrap())
        .execute(s.pool())
        .await
        .unwrap();
    let before = run(&s, "activity", json!({})).await;
    let result = run(&s, "maintenance.review", json!({})).await;
    assert_eq!(result, run(&s, "maintenance.review", json!({})).await);
    for reason in ["duplicate", "contradiction", "stale", "orphan"] {
        assert!(
            result["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["reason"] == reason)
        );
    }
    assert_eq!(before, run(&s, "activity", json!({})).await);
}

fn supersedes(a: &Value, b: &Value, sr: i64, tr: i64) -> Value {
    json!({"source":a,"target":b,"source_revision":sr,"target_revision":tr,"relation":"supersedes"})
}

#[tokio::test]
async fn supersession_requires_same_scope_and_both_live_revisions() {
    let (_temp, s) = setup().await;
    let a = create(&s, "latest").await;
    let b = create(&s, "previous").await;
    let project = run(&s, "projects.create", json!({"name":"separate"})).await["id"].clone();
    let mut scoped = new("separate");
    scoped["project_id"] = project.clone();
    let c = run(&s, "memories.create", scoped).await["id"].clone();
    for op in ["relations.create", "relations.delete"] {
        assert_eq!(
            s.execute("owner", op, supersedes(&a, &c, 1, 1))
                .await
                .unwrap_err()
                .status,
            409
        );
    }
    for (op, tr) in [("relations.create", 1), ("relations.delete", 2)] {
        let original = run(&s, "graph", json!({})).await;
        let change = supersedes(&a, &b, 1, tr);
        for field in ["source_revision", "target_revision"] {
            let mut bad = change.clone();
            for (value, status) in [
                (json!(7), 412),
                (json!("1"), 400),
                (json!(0), 400),
                (Value::Null, 400),
            ] {
                bad[field] = value;
                assert_eq!(
                    s.execute("owner", op, bad.clone())
                        .await
                        .unwrap_err()
                        .status,
                    status
                );
            }
            bad.as_object_mut().unwrap().remove(field);
            assert_eq!(s.execute("owner", op, bad).await.unwrap_err().status, 400);
        }
        assert_eq!(run(&s, "graph", json!({})).await, original);
        if op == "relations.delete" {
            assert_eq!(
                s.execute(
                    "owner",
                    "memories.update",
                    json!({"id":a,"expected_revision":1,"project_id":project})
                )
                .await
                .unwrap_err()
                .status,
                409
            );
        }
        run(&s, op, change).await;
        assert_eq!(
            run(&s, "memories.get", json!({"id":b})).await["revision"],
            tr + 1
        );
    }
    run(
        &s,
        "memories.archive",
        json!({"id":b,"expected_revision":3}),
    )
    .await;
    assert_eq!(
        s.execute("owner", "relations.create", supersedes(&a, &b, 1, 4))
            .await
            .unwrap_err()
            .status,
        409
    );
    assert_eq!(
        run(&s, "memories.get", json!({"id":b})).await["status"],
        "archived"
    );
}

#[tokio::test]
async fn removing_a_legacy_supersession_never_unarchives_the_target() {
    let (_temp, s) = setup().await;
    let a = create(&s, "new").await;
    let b = create(&s, "old").await;
    run(
        &s,
        "memories.archive",
        json!({"id":b,"expected_revision":1}),
    )
    .await;
    sqlx::query("INSERT INTO relations(source,target,relation) VALUES(?,?,'supersedes')")
        .bind(a.as_str().unwrap())
        .bind(b.as_str().unwrap())
        .execute(s.pool())
        .await
        .unwrap();
    run(&s, "relations.delete", supersedes(&a, &b, 1, 2)).await;
    let unchanged = run(&s, "memories.get", json!({"id":b})).await;
    assert_eq!(unchanged["revision"], 2);
    assert_eq!(unchanged["status"], "archived");
}

fn finalize(id: &Value, revision: i64) -> Value {
    json!({"id":id,"expected_revision":revision,"confirm_merged_source":true})
}

#[tokio::test]
async fn owner_can_finalize_only_the_direct_merged_source_after_target_edits() {
    let (_temp, s) = setup().await;
    let a = create(&s, "source").await;
    let b = create(&s, "target").await;
    assert_eq!(
        s.execute("owner", "memories.purge", finalize(&a, 1))
            .await
            .unwrap_err()
            .status,
        409
    );
    let merge_id = run(&s, "maintenance.merge", merge(&s, &a, &b).await).await["id"].clone();
    let target = run(
        &s,
        "memories.update",
        json!({"id":b,"expected_revision":2,"content":"retained changes"}),
    )
    .await;
    assert_eq!(
        s.execute("owner", "maintenance.undo", json!({"id":merge_id}))
            .await
            .unwrap_err()
            .status,
        412
    );
    assert_eq!(
        run(&s, "memories.get", json!({"id":a})).await["revision"],
        3
    );
    assert_eq!(
        run(&s, "memories.revisions", json!({"id":a})).await["revisions"][0]["revision"],
        2
    );
    for (actor, body, status) in [
        ("agent:1", finalize(&a, 2), 403),
        ("owner", json!({"id":a,"expected_revision":2}), 409),
        (
            "owner",
            json!({"id":a,"expected_revision":2,"confirm_merged_source":"true"}),
            400,
        ),
        ("owner", json!({"id":a,"confirm_merged_source":true}), 428),
        ("owner", finalize(&a, 3), 412),
        ("owner", finalize(&b, 3), 409),
    ] {
        assert_eq!(
            s.execute(actor, "memories.purge", body)
                .await
                .unwrap_err()
                .status,
            status
        );
    }
    run(&s, "memories.purge", finalize(&a, 2)).await;
    assert_eq!(
        s.execute("owner", "memories.get", json!({"id":a}))
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(
        s.execute("owner", "maintenance.undo", json!({"id":merge_id}))
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(run(&s, "memories.get", json!({"id":b})).await, target);
    let history = run(&s, "activity", json!({})).await;
    let event = &history["events"][1];
    assert_eq!(event["operation"], "maintenance.finalize");
    assert_eq!(event["resource_id"], merge_id);
    assert_eq!(event["details"]["target"], b);
    assert_eq!(event["details"]["source"], a);
    run(&s, "memories.purge", json!({"id":b,"expected_revision":3})).await;
}

#[tokio::test]
async fn chained_merges_finalize_from_the_leaf_only() {
    let (_temp, s) = setup().await;
    let a = create(&s, "a").await;
    let b = create(&s, "b").await;
    let c = create(&s, "c").await;
    run(&s, "maintenance.merge", merge(&s, &a, &b).await).await;
    let mut second = preview_request(&b, &c);
    second["source_revision"] = json!(2);
    let preview = run(&s, "maintenance.merge", second).await;
    run(&s, "maintenance.merge", apply_request(&preview)).await;
    let target = run(&s, "memories.get", json!({"id":c})).await;
    assert_eq!(
        s.execute("owner", "memories.purge", finalize(&b, 3))
            .await
            .unwrap_err()
            .status,
        409
    );
    assert_eq!(run(&s, "memories.get", json!({"id":a})).await["id"], c);
    run(&s, "memories.purge", finalize(&a, 2)).await;
    assert_eq!(run(&s, "memories.get", json!({"id":b})).await["id"], c);
    run(&s, "memories.purge", finalize(&b, 3)).await;
    assert_eq!(run(&s, "memories.get", json!({"id":c})).await, target);
}

#[tokio::test]
async fn undo_and_finalization_cannot_both_win() {
    let (temp, s) = setup().await;
    let a = create(&s, "source").await;
    let b = create(&s, "target").await;
    let id = run(&s, "maintenance.merge", merge(&s, &a, &b).await).await["id"].clone();
    let other = Service::open(temp.path().join("anki.db")).await.unwrap();
    let (undo, purge) = tokio::join!(
        s.execute("owner", "maintenance.undo", json!({"id":id})),
        other.execute("owner", "memories.purge", finalize(&a, 2))
    );
    match (undo, purge) {
        (Ok(_), Err(e)) => assert_eq!(e.status, 412),
        (Err(e), Ok(_)) => assert_eq!(e.status, 404),
        other => panic!("unexpected competing operation results {other:?}"),
    }
}

#[tokio::test]
async fn reindex_rejects_writes_without_waiting_and_releases_on_drop_and_failure() {
    use std::task::{Context, Poll, Waker};
    let (_temp, s) = setup().await;
    let a = create(&s, "alpha").await;
    let b = create(&s, "beta").await;
    let peer = s.clone();
    let pending = new("retry");
    // Prevent the rebuild from completing without depending on sleep timings.
    let blocker = s.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    {
        let mut job = Box::pin(s.execute("owner", "reindex", json!({})));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(job.as_mut().poll(&mut cx).is_pending());
        for (op, body) in [
            ("memories.create", pending.clone()),
            ("projects.create", json!({"name":"project"})),
            ("projects.rename", json!({})),
            ("projects.delete", json!({})),
            ("maintenance.merge", merge(&s, &a, &b).await),
            ("reindex", json!({})),
        ] {
            let mut attempt = std::pin::pin!(peer.execute("owner", op, body));
            let Poll::Ready(Err(err)) = attempt.as_mut().poll(&mut cx) else {
                panic!("{op} did not fail fast")
            };
            assert_eq!(err.status, 503);
            assert_eq!(err.code, "reindexing");
            assert!(err.message.contains("Retry"));
        }
        assert_eq!(run(&peer, "memories.get", json!({"id":a})).await["id"], a);
        assert_eq!(
            run(&peer, "search", json!({"query":"alpha"})).await["results"][0]["id"],
            a
        );
        let preview = preview_request(&a, &b);
        assert_eq!(
            run(&peer, "maintenance.merge", preview).await["preview"],
            true
        );
        drop(job);
    }
    blocker.rollback().await.unwrap();
    run(&peer, "memories.create", pending).await;
    sqlx::query("CREATE TRIGGER reject_rebuild BEFORE DELETE ON search_sections BEGIN SELECT RAISE(ABORT,'test failure'); END")
        .execute(s.pool()).await.unwrap();
    assert_eq!(
        s.execute("owner", "reindex", json!({}))
            .await
            .unwrap_err()
            .status,
        500
    );
    sqlx::query("DROP TRIGGER reject_rebuild")
        .execute(s.pool())
        .await
        .unwrap();
    create(&peer, "after failure").await;
    run(&peer, "reindex", json!({})).await;
    create(&s, "after success").await;
}

#[tokio::test]
async fn merge_token_binds_content_ids_revisions_and_both_graph_versions() {
    let (temp, s) = setup().await;
    let other = Service::open(temp.path().join("anki.db")).await.unwrap();
    let a = create(&s, "source").await;
    let b = create(&s, "target").await;
    let c = create(&s, "neighbor").await;
    let mut request = preview_request(&a, &b);
    request["content"] = json!("edited draft\n# Heading | 42");
    let preview = run(&s, "maintenance.merge", request.clone()).await;
    assert!(preview["preview_token"].is_string());
    request["idempotency_key"] = json!(key());
    let again = run(&other, "maintenance.merge", request.clone()).await;
    assert_eq!(preview["preview_token"], again["preview_token"]);
    let mut apply = apply_request(&preview);
    let mut missing = apply.clone();
    missing.as_object_mut().unwrap().remove("preview_token");
    assert_eq!(
        s.execute("owner", "maintenance.merge", missing)
            .await
            .unwrap_err()
            .status,
        400
    );
    for (field, changed) in [
        ("source", c.clone()),
        ("target", c.clone()),
        ("preview_token", json!("different")),
        ("content", json!("edited draft\n# Heading | 43")),
    ] {
        let mut bad = apply.clone();
        bad[field] = changed;
        assert_eq!(
            s.execute("owner", "maintenance.merge", bad)
                .await
                .unwrap_err()
                .status,
            412
        );
    }
    for (source, target) in [(&a, &c), (&c, &b)] {
        edge(&other, source, target, "related_to").await;
        let before = run(&other, "graph", json!({})).await;
        let err = s
            .execute("owner", "maintenance.merge", apply.clone())
            .await
            .unwrap_err();
        assert_eq!(err.status, 412);
        assert!(err.message.contains("fresh preview"));
        assert_eq!(run(&s, "graph", json!({})).await, before);
        run(
            &other,
            "relations.delete",
            json!({"source":source,"target":target,"relation":"related_to"}),
        )
        .await;
        assert_eq!(
            s.execute("owner", "maintenance.merge", apply.clone())
                .await
                .unwrap_err()
                .status,
            412
        );
        let fresh = run(&s, "maintenance.merge", request.clone()).await;
        assert_ne!(apply["preview_token"], fresh["preview_token"]);
        apply = apply_request(&fresh);
    }
    for (id, field) in [(&a, "source_revision"), (&b, "target_revision")] {
        run(
            &other,
            "memories.update",
            json!({"id":id,"expected_revision":1,"summary":"changed"}),
        )
        .await;
        apply[field] = json!(2);
        assert_eq!(
            s.execute("owner", "maintenance.merge", apply)
                .await
                .unwrap_err()
                .status,
            412
        );
        request[field] = json!(2);
        apply = apply_request(&run(&s, "maintenance.merge", request.clone()).await);
    }
    let receipt = run(&s, "maintenance.merge", apply.clone()).await;
    assert_eq!(receipt["memory"]["content"], request["content"]);
    assert_eq!(receipt, run(&other, "maintenance.merge", apply).await);
}

#[tokio::test]
async fn graph_truncation_respects_depth_and_probes_a_full_frontier() {
    let (_temp, s) = setup().await;
    let a = create(&s, "Root").await;
    let b = create(&s, "Incoming").await;
    let c = create(&s, "Second hop").await;
    edge(&s, &b, &a, "references").await;
    edge(&s, &a, &b, "related_to").await;
    edge(&s, &b, &c, "depends_on").await;
    for (depth, limit, count, truncated) in [
        (1, 1, 1, true),
        (1, 2, 2, false),
        (2, 2, 2, true),
        (2, 3, 3, false),
        (4, 3, 3, false),
    ] {
        let graph = run(&s, "graph", json!({"root":a,"depth":depth,"limit":limit})).await;
        assert_eq!(graph["truncated"], truncated, "{graph}");
        let nodes = graph["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), count);
        for edge in graph["edges"].as_array().unwrap() {
            for endpoint in ["source", "target"] {
                assert!(nodes.iter().any(|node| node["id"] == edge[endpoint]));
            }
        }
    }
    let full_layer = run(&s, "graph", json!({"root":b,"limit":2})).await;
    assert_eq!(full_layer["truncated"], true);
    assert_eq!(full_layer["nodes"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn graph_truncation_counts_only_visible_nodes() {
    let (_temp, s) = setup().await;
    assert_eq!(run(&s, "graph", json!({})).await["truncated"], false);
    let root = create(&s, "Shared").await;
    let project = run(&s, "projects.create", json!({"name":"Private"})).await;
    let mut scoped = new("Project only");
    scoped["project_id"] = project["id"].clone();
    let private = run(&s, "memories.create", scoped).await;
    let archived = create(&s, "Archived").await;
    edge(&s, &root, &private["id"], "references").await;
    edge(&s, &archived, &root, "references").await;
    run(
        &s,
        "memories.archive",
        json!({"id":archived,"expected_revision":1}),
    )
    .await;
    for mut q in [json!({"limit":1}), json!({"root":root,"limit":1})] {
        let shared = run(&s, "graph", q.clone()).await;
        assert_eq!(shared["truncated"], false);
        assert_eq!(shared["nodes"][0]["id"], root);
        q["project"] = project["id"].clone();
        let capped = run(&s, "graph", q.clone()).await;
        assert_eq!(capped["truncated"], true);
        assert_eq!(capped["nodes"].as_array().unwrap().len(), 1);
        assert_eq!(capped["edges"], json!([]));
        q["limit"] = json!(2);
        let exact = run(&s, "graph", q).await;
        assert_eq!(exact["truncated"], false);
        assert_eq!(exact["edges"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn graph_truncation_distinguishes_exact_and_overflowing_edge_caps() {
    let (_temp, s) = setup().await;
    for n in 0..46 {
        create(&s, &format!("Node {n}")).await;
    }
    sqlx::query(
        "INSERT INTO relations(source,target,relation)
        SELECT a.id,b.id,'references' FROM memories a CROSS JOIN memories b
        WHERE a.id!=b.id ORDER BY a.id,b.id LIMIT 2000",
    )
    .execute(s.pool())
    .await
    .unwrap();
    let exact = run(&s, "graph", json!({"limit":46})).await;
    assert_eq!(exact["truncated"], false);
    assert_eq!(exact["edges"].as_array().unwrap().len(), 2000);
    edge(
        &s,
        &exact["nodes"][0]["id"],
        &exact["nodes"][1]["id"],
        "related_to",
    )
    .await;
    let capped = run(&s, "graph", json!({"limit":46})).await;
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["nodes"], exact["nodes"]);
    assert_eq!(capped["edges"].as_array().unwrap().len(), 2000);
}
