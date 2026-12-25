use anki_application::Service;
use serde_json::{Value, json};
use uuid::Uuid;

const CLAIM: &str = "maintenance.claim";
const RESOLVE: &str = "maintenance.resolve";
fn key() -> String {
    Uuid::now_v7().to_string()
}
async fn run(s: &Service, op: &str, input: Value) -> Value {
    s.execute("owner", op, input).await.unwrap()
}
async fn memory(s: &Service, scope: Option<&str>, content: &str) -> String {
    run(
        s,
        "memories.create",
        json!({"project_id":scope,"title":"Test","content":content,
        "kind":"preference","idempotency_key":key()}),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .into()
}
async fn review(s: &Service) -> Value {
    s.maintenance_control("run").await.unwrap();
    s.maintenance_next(8000).await.unwrap().unwrap()
}

#[tokio::test]
async fn retired_dispatch_cannot_claim_or_resolve_even_for_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let id = memory(&s, None, "Remember the previous timezone").await;
    let r = review(&s).await;
    for actor in ["owner", "agent:a", "maintenance"] {
        for op in [CLAIM, RESOLVE] {
            let error = s
                .execute(
                    actor,
                    op,
                    json!({"review_id":r["review_id"],
                "focus_ids":[id],"decisions":[]}),
                )
                .await
                .unwrap_err();
            assert_eq!(error.status, 404);
        }
    }
    assert_eq!(s.maintenance_control("status").await.unwrap()["pending"], 1);
    s.maintenance_finish(
        r["review_id"].as_str().unwrap(),
        json!({
            "actions":[{"action":"skip","reason":"No change"}]
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn focus_is_scoped_complete_disjoint_and_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let p = run(&s, "projects.create", json!({"name":"Example"})).await;
    let project = p["id"].as_str();
    let other = run(&s, "projects.create", json!({"name":"Another"})).await;
    let hidden = memory(&s, other["id"].as_str(), "Hidden").await;
    let pinned = memory(&s, project, "Pinned").await;
    run(
        &s,
        "memories.update",
        json!({"id":pinned,"expected_revision":1,"importance":"pinned"}),
    )
    .await;
    let body = "é\"".repeat(300);
    let long = memory(&s, project, &body).await;
    let shared = memory(&s, None, "Shared").await;
    let first = memory(&s, project, "First").await;
    let second = memory(&s, project, "Second").await;
    run(
        &s,
        "capture",
        json!({"idempotency_key":key(),"memories":[],"project_name":"example",
        "focus_ids":[long,pinned,hidden,first,shared,first,second]}),
    )
    .await;
    let c = review(&s).await;
    assert_eq!(c["memories"].as_array().unwrap().len(), 3);
    assert!(
        c["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == long && m["content"] == body)
    );
    for id in [&hidden, &shared, &pinned] {
        assert!(!c.to_string().contains(id));
    }
    for bad in [
        json!({"focus_ids":["bad id"]}),
        json!({"focus_ids":vec!["x";9]}),
        json!({"project_name":"Example","project_id":p["id"],"focus_ids":[first]}),
        json!({"project_id":null,"focus_ids":[first]}),
        json!({"project_name":"Unknown","focus_ids":[hidden]}),
    ] {
        let mut input = json!({"idempotency_key":key(),"memories":[]});
        input
            .as_object_mut()
            .unwrap()
            .extend(bad.as_object().unwrap().clone());
        assert!(s.execute("owner", "capture", input).await.is_err());
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM projects")
            .fetch_one(s.pool())
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn retries_are_atomic_and_automatic_events_are_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let added = run(
        &s,
        "capture",
        json!({"idempotency_key":key(),"memories":[
        {"title":"Test","kind":"preference","content":"The prior setting"}]}),
    )
    .await;
    let id = &added["ids"][0];
    memory(&s, None, "The alternate setting").await;
    memory(&s, None, "Something else").await;
    let r = review(&s).await;
    let lease = r["review_id"].as_str().unwrap();
    let update =
        json!({"action":"update","source":id,"content":"A revised setting","reason":"Correction"});
    let invalid = json!({"actions":[update,{"action":"purge","source":id,"reason":"Invalid"}]});
    assert!(s.maintenance_finish(lease, invalid).await.is_err());
    let proposal = json!({"actions":[update]});
    let result = s.maintenance_finish(lease, proposal.clone()).await.unwrap();
    assert_eq!(result["updated"], 1);
    assert_eq!(s.maintenance_finish(lease, proposal).await.unwrap(), result);
    assert_eq!(
        run(&s, "memories.get", json!({"id":id})).await["revision"],
        2
    );
    run(&s, "memories.purge", json!({"id":id,"expected_revision":2})).await;
    let flags: Vec<bool> =
        sqlx::query_scalar("SELECT coalesce(details->>'automatic',0) FROM activity ORDER BY seq")
            .fetch_all(s.pool())
            .await
            .unwrap();
    assert_eq!(flags, [true, false, false, true, false]);
    assert!(
        sqlx::query("UPDATE activity SET details='{}'")
            .execute(s.pool())
            .await
            .is_err()
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM background_reviews WHERE versions LIKE '%setting%'"
        )
        .fetch_one(s.pool())
        .await
        .unwrap(),
        0
    );
}

#[tokio::test]
async fn scheduler_discovers_evidence_and_resumes_a_durable_bounded_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let s = Service::open(path.clone()).await.unwrap();
    for content in [
        "Duplicate",
        "DUPLICATE",
        "Run tests before every new release",
        "Run tests before every new release candidate",
        "Stale",
        "Orphan",
        "Fresh",
    ] {
        memory(&s, None, content).await;
    }
    let a = memory(&s, None, "Contradiction A").await;
    let b = memory(&s, None, "Contradiction B").await;
    run(
        &s,
        "relations.create",
        json!({"source":a,"target":b,"relation":"contradicts"}),
    )
    .await;
    sqlx::raw_sql(
        "UPDATE memories SET updated_at=datetime('now','-91 days') WHERE content='Stale';
        UPDATE memories SET updated_at=datetime('now','-31 days') WHERE content='Orphan';",
    )
    .execute(s.pool())
    .await
    .unwrap();
    for i in 0..60 {
        memory(&s, None, &format!("Number {i}")).await;
    }
    assert!(s.maintenance_tick_with(15, 24, 7).await.unwrap());
    let state = "SELECT incremental,daily,weekly,(SELECT count(*) FROM maintenance_dirty),cursor FROM maintenance_schedule";
    let (inc, daily, weekly, n, cursor): (i64, i64, i64, i64, String) =
        sqlx::query_as(state).fetch_one(s.pool()).await.unwrap();
    assert!(inc > 0 && daily > 0 && weekly > 0 && !cursor.is_empty());
    assert_eq!(n, 5);
    s.pool().close().await;
    let s = Service::open(path).await.unwrap();
    assert!(!s.maintenance_tick_with(15, 24, 7).await.unwrap());
    let (_, d, w, n, cursor): (i64, i64, i64, i64, Option<String>) =
        sqlx::query_as(state).fetch_one(s.pool()).await.unwrap();
    assert_eq!((d, w, n, cursor), (daily, weekly, 0, None));
    for reason in ["duplicate", "similar", "contradiction", "orphan", "stale"] {
        let result = run(&s, "maintenance.review", json!({"reason":reason})).await;
        assert_eq!(result["candidates"][0]["reason"], reason);
    }
    assert_eq!(
        s.maintenance_control("status").await.unwrap()["pending"],
        69
    );
    let more = memory(&s, None, "New submission").await;
    sqlx::query("UPDATE maintenance_schedule SET incremental=unixepoch()-61")
        .execute(s.pool())
        .await
        .unwrap();
    s.maintenance_tick().await.unwrap();
    let dirty = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM maintenance_dirty WHERE memory_id=?)",
        )
        .bind(&more)
        .fetch_one(s.pool())
        .await
        .unwrap()
    };
    assert!(dirty().await);
    s.maintenance_tick_with(1, 24, 7).await.unwrap();
    assert!(!dirty().await);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM memories WHERE status!='active'")
            .fetch_one(s.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn superseded_targets_stay_out_of_automatic_reviews_even_after_reaffirmation() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let source = memory(&s, None, "Current preference").await;
    let target = memory(&s, None, "Earlier preference").await;
    let review = review(&s).await;
    let edge = json!({"source":source,"target":target,"relation":"supersedes"});
    let mut decision = edge.clone();
    decision["action"] = json!("link");
    decision["reason"] = json!("Newer evidence");
    s.maintenance_finish(
        review["review_id"].as_str().unwrap(),
        json!({"actions":[decision]}),
    )
    .await
    .unwrap();
    let mut reaffirm = edge;
    reaffirm["source_revision"] = json!(1);
    reaffirm["target_revision"] = json!(2);
    run(&s, "relations.create", reaffirm).await;
    run(
        &s,
        "capture",
        json!({"idempotency_key":key(),"memories":[],"focus_ids":[source,target]}),
    )
    .await;
    s.maintenance_control("reorganize").await.unwrap();
    let r = s.maintenance_next(8000).await.unwrap().unwrap();
    assert_eq!(r["anchor"], source);
    assert!(!r.to_string().contains(&target));
    decision["action"] = json!("unlink");
    assert!(
        s.maintenance_finish(
            r["review_id"].as_str().unwrap(),
            json!({"actions":[decision]})
        )
        .await
        .is_err()
    );
    assert_eq!(
        run(&s, "memories.get", json!({"id":target})).await["status"],
        "superseded"
    );
}
