use anki_application::Service;
use serde_json::{Value, json};
use uuid::Uuid;

async fn write(s: &Service, op: &str, body: Value) -> Value {
    s.execute("owner", op, body).await.unwrap()
}

async fn capture(s: &Service, project: &str) -> Value {
    write(s, "capture", json!({
        "idempotency_key":Uuid::now_v7().to_string(), "project_name":project,
        "memories":[
            {"title":"Backups","content":"Walnut database snapshots run every evening.","kind":"fact"},
            {"title":"Backups","content":"Verify Walnut database snapshots before restore.","kind":"procedure"}
        ]
    })).await
}

async fn claim(s: &Service) -> Value {
    s.maintenance_control("run").await.unwrap();
    s.maintenance_next(110_000)
        .await
        .unwrap()
        .expect("ready review")
}

fn id(review: &Value) -> &str {
    review["review_id"].as_str().unwrap()
}

fn skip() -> Value {
    json!({"actions":[{"action":"skip","reason":"No change needed"}]})
}

async fn pending(s: &Service) -> usize {
    s.maintenance_control("status").await.unwrap()["pending"]
        .as_u64()
        .unwrap() as usize
}

#[tokio::test]
async fn cross_process_exclusion_replay_and_no_automatic_feedback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Service::open(path.clone()).await.unwrap();
    let b = Service::open(path.clone()).await.unwrap();
    let pair = capture(&a, "Local").await;
    assert!(a.maintenance_next(110_000).await.unwrap().is_none());
    let initial = a.maintenance_control("status").await.unwrap();
    assert_eq!(initial["pending"], 2);
    assert!(initial["next_run_at"].as_str().unwrap().ends_with('Z'));
    a.maintenance_control("run").await.unwrap();
    let (one, two) = tokio::join!(a.maintenance_next(110_000), b.maintenance_next(110_000));
    let mut reviews: Vec<Value> = [one.unwrap(), two.unwrap()].into_iter().flatten().collect();
    assert_eq!(reviews.len(), 1);
    let review = reviews.pop().unwrap();
    assert_eq!(review["memories"].as_array().unwrap().len(), 2);
    let proposal = json!({"actions":[{"action":"link","source":pair["ids"][0],
        "target":pair["ids"][1],"relation":"related_to","reason":"do not persist this rationale"}]});
    let receipt = b
        .maintenance_finish(id(&review), proposal.clone())
        .await
        .unwrap();
    assert_eq!(receipt["applied"], 1);
    a.pool().close().await;
    b.pool().close().await;
    let s = Service::open(path).await.unwrap();
    assert_eq!(
        s.maintenance_finish(id(&review), proposal).await.unwrap(),
        receipt
    );
    assert_eq!(
        s.maintenance_finish(id(&review), skip())
            .await
            .unwrap_err()
            .status,
        409
    );
    s.maintenance_tick_with(0, 0, 0).await.unwrap();
    let status = s.maintenance_control("run").await.unwrap();
    assert_eq!(status["pending"], 0);
    assert_eq!(status["links_created"], 1);
    assert!(status["last_success_at"].as_str().unwrap().ends_with('Z'));
    assert!(s.maintenance_next(110_000).await.unwrap().is_none());
    let event: String =
        sqlx::query_scalar("SELECT details FROM activity WHERE actor='maintenance'")
            .fetch_one(s.pool())
            .await
            .unwrap();
    let details: Value = serde_json::from_str(&event).unwrap();
    assert_eq!(details["automatic"], true);
    assert!(details["reason"].is_string());
    assert!(!event.contains("persist"));
    let old = s.maintenance_control("reorganize").await.unwrap();
    assert_eq!(old["pending"], 2);
}

#[tokio::test]
async fn revision_graph_expiry_and_pause_invalidate_the_entire_cluster() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let pair = capture(&s, "Quarry").await;
    let ids = &pair["ids"];
    let review = claim(&s).await;
    write(
        &s,
        "memories.update",
        json!({"id":ids[1],"expected_revision":1,"content":"Walnut changed."}),
    )
    .await;
    assert_eq!(
        s.maintenance_finish(id(&review), skip())
            .await
            .unwrap_err()
            .status,
        412
    );
    s.maintenance_defer(id(&review), 60).await.unwrap();
    let review = claim(&s).await;
    // Restoring the same visible graph must still invalidate the lease.
    for op in ["relations.create", "relations.delete"] {
        write(
            &s,
            op,
            json!({"source":ids[0],"target":ids[1],"relation":"references"}),
        )
        .await;
    }
    assert_eq!(
        s.maintenance_finish(id(&review), skip())
            .await
            .unwrap_err()
            .status,
        412
    );
    s.maintenance_defer(id(&review), 60).await.unwrap();
    let old = claim(&s).await;
    sqlx::raw_sql(
        "UPDATE maintenance_locks SET until_at=1; UPDATE background_reviews SET expires_at=1",
    )
    .execute(s.pool())
    .await
    .unwrap();
    let current = claim(&s).await;
    assert!(s.maintenance_finish(id(&old), skip()).await.is_err());
    s.maintenance_defer(id(&old), 3600).await.unwrap();
    assert!(s.maintenance_next(110_000).await.unwrap().is_none());
    let paused = s.maintenance_control("pause").await.unwrap();
    assert_eq!(paused["paused"], true);
    assert!(paused["next_run_at"].is_null());
    assert!(s.maintenance_next(110_000).await.unwrap().is_none());
    s.maintenance_control("resume").await.unwrap();
    assert!(s.maintenance_finish(id(&current), skip()).await.is_err());
    let next = claim(&s).await;
    s.maintenance_finish(id(&next), skip()).await.unwrap();
    assert_eq!(pending(&s).await, 0);
}

#[tokio::test]
async fn deferral_survives_restart_and_does_not_hold_locks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let s = Service::open(path.clone()).await.unwrap();
    capture(&s, "First").await;
    let review = claim(&s).await;
    let invalid = json!({"actions":[{"action":"archive","reason":"old","source":review["anchor"]},
        {"action":"link","source":"outside","target":review["anchor"],"reason":"invalid","relation":"references"}]});
    assert!(s.maintenance_finish(id(&review), invalid).await.is_err());
    s.maintenance_defer(id(&review), 300).await.unwrap();
    s.maintenance_defer(id(&review), 0).await.unwrap();
    s.pool().close().await;
    let s = Service::open(path).await.unwrap();
    s.maintenance_tick_with(0, 0, 0).await.unwrap();
    assert_eq!(pending(&s).await, 2);
    let counts:(i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM maintenance_locks),
        (SELECT count(*) FROM memories WHERE status='active'),(SELECT count(*) FROM activity WHERE actor='maintenance')")
        .fetch_one(s.pool()).await.unwrap();
    assert_eq!(counts, (0, 2, 0));
    assert!(s.maintenance_next(110_000).await.unwrap().is_none());
    let retry = claim(&s).await;
    assert_ne!(id(&review), id(&retry));
    s.maintenance_finish(id(&retry), skip()).await.unwrap();
    assert_eq!(pending(&s).await, 0);
}

#[tokio::test]
async fn hints_respect_scope_and_replay_does_not_requeue() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let a = capture(&s, "A").await;
    let b = capture(&s, "B").await;
    for _ in 0..2 {
        let r = claim(&s).await;
        s.maintenance_finish(id(&r), skip()).await.unwrap();
    }
    assert_eq!(pending(&s).await, 0);
    let input = json!({"memories":[],"idempotency_key":Uuid::now_v7().to_string(),
        "focus_ids":[a["ids"][0],b["ids"][1],"unknown"]});
    let mut cooldown = input.clone();
    cooldown["idempotency_key"] = json!(Uuid::now_v7().to_string());
    write(&s, "capture", cooldown).await;
    assert_eq!(pending(&s).await, 0);
    sqlx::query("UPDATE background_jobs SET reviewed_at=1,changed_at=1")
        .execute(s.pool())
        .await
        .unwrap();
    let receipt = write(&s, "capture", input.clone()).await;
    assert_eq!(
        receipt,
        json!({"ids":[],"saved":0,"duplicates":0,"project_id":null})
    );
    assert_eq!(pending(&s).await, 2);
    for _ in 0..2 {
        let review = claim(&s).await;
        let scope = if review["anchor"] == a["ids"][0] {
            &a
        } else {
            &b
        };
        for memory in review["memories"].as_array().unwrap() {
            assert!(scope["ids"].as_array().unwrap().contains(&memory["id"]));
        }
        assert!(
            input["focus_ids"]
                .as_array()
                .unwrap()
                .contains(&review["anchor"])
        );
        s.maintenance_finish(id(&review), skip()).await.unwrap();
    }
    assert_eq!(write(&s, "capture", input.clone()).await, receipt);
    assert_eq!(pending(&s).await, 0);
    sqlx::query("UPDATE background_jobs SET reviewed_at=1,changed_at=1")
        .execute(s.pool())
        .await
        .unwrap();
    let mut scoped = input;
    scoped["project_id"] = a["project_id"].clone();
    scoped["idempotency_key"] = json!(Uuid::now_v7().to_string());
    write(&s, "capture", scoped).await;
    assert_eq!(pending(&s).await, 1);
    let review = claim(&s).await;
    assert_eq!(review["anchor"], a["ids"][0]);
}

#[tokio::test]
async fn manual_changes_and_purge_update_eligibility_without_waiting_for_a_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let create = |kind: &str, importance: &str| {
        write(
            &s,
            "memories.create",
            json!({
        "idempotency_key":Uuid::now_v7().to_string(),"project_id":null,"kind":kind,
        "importance":importance,"title":"Manual","content":"Saved without capture."}),
        )
    };
    create("note", "normal").await;
    create("preference", "pinned").await;
    let m = create("preference", "normal").await;
    assert_eq!(pending(&s).await, 1);
    assert!(s.maintenance_next(110_000).await.unwrap().is_none());
    let review = claim(&s).await;
    s.maintenance_finish(id(&review), skip()).await.unwrap();
    assert_eq!(pending(&s).await, 0);
    write(
        &s,
        "memories.update",
        json!({"id":m["id"],"expected_revision":1,"title":"New manual title"}),
    )
    .await;
    assert_eq!(pending(&s).await, 1);
    let review = claim(&s).await;
    write(
        &s,
        "memories.purge",
        json!({"id":m["id"],"expected_revision":2}),
    )
    .await;
    assert!(s.maintenance_finish(id(&review), skip()).await.is_err());
    s.maintenance_defer(id(&review), 60).await.unwrap();
    assert_eq!(
        s.maintenance_control("reorganize").await.unwrap()["pending"],
        0
    );
}

#[tokio::test]
async fn large_cluster_rechecks_even_the_last_member_and_releases_every_lease() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    // Exercise a single context with more IDs than a 999-bind query permits.
    sqlx::raw_sql(
        r#"
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1100)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
            importance,status,revision,created_at,created_by,updated_at,updated_by,review_title)
        SELECT printf('m%04d',i),'Walnut','','Item '||i,'preference',NULL,'[]','[]',
            'normal','active',1,'2020-01-01','owner','2020-01-01','owner','walnut' FROM n;
        INSERT INTO memory_revisions
            SELECT id,revision,json_object('id',id,'revision',revision,'title',title,
                'summary',summary,'content',content,'kind',kind,'project_id',project_id,
                'tags',json(tags),'references',json("references"),'importance',importance,
                'status',status,'created_at',created_at,'created_by',created_by,
                'updated_at',updated_at,'updated_by',updated_by) FROM memories;
    "#,
    )
    .execute(s.pool())
    .await
    .unwrap();
    let review = claim(&s).await;
    let rows = review["memories"].as_array().unwrap();
    assert_eq!(rows.len(), 1100);
    write(
        &s,
        "memories.update",
        json!({"id":rows.last().unwrap()["id"],
        "expected_revision":1,"content":"Updated by the owner."}),
    )
    .await;
    assert_eq!(
        s.maintenance_finish(id(&review), skip())
            .await
            .unwrap_err()
            .status,
        412
    );
    s.maintenance_defer(id(&review), 0).await.unwrap();
    let retry = claim(&s).await;
    assert_eq!(retry["memories"].as_array().unwrap().len(), 1100);
    s.maintenance_finish(id(&retry), skip()).await.unwrap();
    assert_eq!(pending(&s).await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM maintenance_locks")
            .fetch_one(s.pool())
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn daily_isolates_and_weekly_clusters_need_new_evidence_after_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let pair = capture(&s, "Old").await;
    write(
        &s,
        "relations.create",
        json!({"source":pair["ids"][0],"target":pair["ids"][1],"relation":"related_to"}),
    )
    .await;
    write(
        &s,
        "memories.create",
        json!({"idempotency_key":Uuid::now_v7().to_string(),
        "project_id":pair["project_id"],"title":"Backups","content":"Walnut isolated."}),
    )
    .await;
    s.maintenance_tick().await.unwrap();
    let review = claim(&s).await;
    s.maintenance_finish(id(&review), skip()).await.unwrap();
    assert_eq!(pending(&s).await, 0);
    sqlx::query("UPDATE background_jobs SET reviewed_at=1,changed_at=1")
        .execute(s.pool())
        .await
        .unwrap();
    s.maintenance_tick_with(0, 0, 0).await.unwrap();
    assert_eq!(pending(&s).await, 0);
    write(
        &s,
        "memories.create",
        json!({"idempotency_key":Uuid::now_v7().to_string(),
        "project_id":pair["project_id"],"title":"Backups","content":"Walnut new evidence."}),
    )
    .await;
    s.maintenance_tick_with(0, 0, 0).await.unwrap();
    assert_eq!(
        pending(&s).await,
        1,
        "an unrelated write cannot requeue the scope"
    );
    sqlx::query("UPDATE memories SET updated_at=datetime('now','-31 days') WHERE content='Walnut isolated.'")
        .execute(s.pool()).await.unwrap();
    s.maintenance_tick_with(0, 0, 7).await.unwrap();
    assert_eq!(pending(&s).await, 2, "newly aged orphan");
    write(
        &s,
        "memories.update",
        json!({"id":pair["ids"][0],"expected_revision":1,
        "content":"A newer backup schedule."}),
    )
    .await;
    s.maintenance_tick_with(0, 0, 7).await.unwrap();
    assert_eq!(pending(&s).await, 3);
    s.maintenance_tick_with(0, 0, 0).await.unwrap();
    assert_eq!(pending(&s).await, 4, "changed graph neighbor");
}

#[tokio::test]
async fn overlapping_reviews_can_link_a_completed_neighbor_to_new_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let pair = capture(&s, "Backups").await;
    let first = claim(&s).await;
    s.maintenance_finish(id(&first), skip()).await.unwrap();
    let additional = write(
        &s,
        "memories.create",
        json!({"idempotency_key":Uuid::now_v7().to_string(),
        "project_id":pair["project_id"],"title":"Backups","content":"Walnut snapshot integrity."}),
    )
    .await;
    let next = claim(&s).await;
    assert_eq!(next["anchor"], additional["id"]);
    let neighbor = &pair["ids"][1];
    assert!(
        next["memories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == *neighbor)
    );
    let outcome = s
        .maintenance_finish(
            id(&next),
            json!({"actions":[{
        "action":"link","source":additional["id"],"target":neighbor,
        "relation":"references","reason":"Related evidence"}]}),
        )
        .await
        .unwrap();
    assert_eq!(outcome["links_created"], 1);
    assert_eq!(pending(&s).await, 0);
}

#[tokio::test]
async fn hints_arriving_during_a_lease_survive_both_success_and_deferral() {
    for defer in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Service::open(dir.path().join("db")).await.unwrap();
        capture(&s, "Local").await;
        let r = claim(&s).await;
        let neighbor = &r["memories"][1]["id"];
        write(
            &s,
            "capture",
            json!({"idempotency_key":Uuid::now_v7().to_string(),
            "memories":[],"focus_ids":[neighbor]}),
        )
        .await;
        if defer {
            s.maintenance_defer(id(&r), 3600).await.unwrap();
        } else {
            s.maintenance_finish(id(&r), skip()).await.unwrap();
        }
        let next = s.maintenance_next(110_000).await.unwrap().unwrap();
        assert_eq!(next["anchor"], *neighbor);
        if defer {
            assert_eq!(next["memories"].as_array().unwrap().len(), 1);
        }
    }
}

#[tokio::test]
async fn overflow_limits_apply_only_to_the_matching_anchor_and_config() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let pair = capture(&s, "Local").await;
    let initial = claim(&s).await;
    let anchor = &initial["anchor"];
    sqlx::query(
        "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap,failures)
                 VALUES(?,'provider-a',1,1)",
    )
    .bind(anchor.as_str())
    .execute(s.pool())
    .await
    .unwrap();
    s.maintenance_defer(id(&initial), 0).await.unwrap();
    for config in ["provider-a", "provider-b", ""] {
        let retry = s
            .maintenance_next_for(110_000, config)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry["anchor"], *anchor);
        assert_eq!(
            retry["memories"].as_array().unwrap().len(),
            if config == "provider-a" { 1 } else { 2 }
        );
        s.maintenance_defer(id(&retry), 0).await.unwrap();
    }
    sqlx::query("UPDATE background_jobs SET due_at=unixepoch()+60 WHERE memory_id=?")
        .bind(anchor.as_str())
        .execute(s.pool())
        .await
        .unwrap();
    let other = s
        .maintenance_next_for(110_000, "provider-a")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(other["anchor"], *anchor);
    assert!(pair["ids"].as_array().unwrap().contains(&other["anchor"]));
}

#[tokio::test]
async fn overflow_retries_the_complete_current_revision_without_optional_history() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let original = write(
        &s,
        "memories.create",
        json!({"idempotency_key":Uuid::now_v7().to_string(),
        "kind":"preference","project_id":null,"title":"Writing","content":"Short history."}),
    )
    .await;
    let body = "Use the longer version for published documents. ".repeat(128);
    write(
        &s,
        "memories.update",
        json!({"id":original["id"],"expected_revision":1,"content":body}),
    )
    .await;
    let r = claim(&s).await;
    assert_eq!(r["revisions"].as_array().unwrap().len(), 1);
    let cap = r.to_string().len() / 4;
    assert!(cap * 3 < body.len());
    sqlx::query(
        "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap,failures)
                 VALUES(?,'fixture',?,1)",
    )
    .bind(original["id"].as_str())
    .bind(cap as i64)
    .execute(s.pool())
    .await
    .unwrap();
    s.maintenance_defer(id(&r), 0).await.unwrap();
    let retry = s
        .maintenance_next_for(110_000, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry["memories"], r["memories"]);
    assert_eq!(retry["revisions"], json!([]));
    s.maintenance_finish(id(&retry), skip()).await.unwrap();
    assert_eq!(pending(&s).await, 0);
}

#[tokio::test]
async fn oversized_focus_traffic_cannot_starve_the_historical_lane() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let old = capture(&s, "Historic").await;
    for n in 0..5 {
        let pair = capture(&s, &format!("New{n}")).await;
        for id in pair["ids"].as_array().unwrap() {
            write(
                &s,
                "memories.update",
                json!({"id":id,"expected_revision":1,
                "content":"A lengthy reference. ".repeat(150)}),
            )
            .await;
        }
    }
    sqlx::query("UPDATE background_jobs SET fresh=CASE WHEN project_id=? THEN 0 ELSE 2 END")
        .bind(old["project_id"].as_str())
        .execute(s.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap,failures)
        SELECT memory_id,'fixture',1,1 FROM background_jobs WHERE fresh=2",
    )
    .execute(s.pool())
    .await
    .unwrap();
    s.maintenance_control("run").await.unwrap();
    let r = s
        .maintenance_next_for(500, "fixture")
        .await
        .unwrap()
        .unwrap();
    assert!(old["ids"].as_array().unwrap().contains(&r["anchor"]));
}

#[tokio::test]
async fn concurrent_work_skips_busy_scopes_then_compares_new_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db");
    let a = Service::open(path.clone()).await.unwrap();
    let b = Service::open(path).await.unwrap();
    let pair = capture(&a, "First").await;
    let active = claim(&a).await;
    let next = write(
        &b,
        "memories.create",
        json!({"idempotency_key":Uuid::now_v7().to_string(),
        "project_id":pair["project_id"],"title":"Backups","content":"Walnut snapshot integrity."}),
    )
    .await;
    let second = capture(&b, "Second").await;
    let parallel = claim(&b).await;
    assert!(
        second["ids"]
            .as_array()
            .unwrap()
            .contains(&parallel["anchor"])
    );
    assert!(b.maintenance_next(110_000).await.unwrap().is_none());
    a.maintenance_finish(id(&active), skip()).await.unwrap();
    let after = b.maintenance_next(110_000).await.unwrap().unwrap();
    assert_eq!(after["anchor"], next["id"]);
    assert_eq!(after["memories"].as_array().unwrap().len(), 3);
    b.maintenance_finish(id(&after), skip()).await.unwrap();
    b.maintenance_finish(id(&parallel), skip()).await.unwrap();
    assert_eq!(pending(&b).await, 0);
}

#[tokio::test]
async fn search_and_recall_reject_oversized_numeric_and_query_string_budgets() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    for op in ["search", "recall"] {
        for budget in [json!(100_001), json!("100001")] {
            let error = s
                .execute("owner", op, json!({"query":"Walnut","budget":budget}))
                .await
                .unwrap_err();
            assert_eq!(error.status, 400);
        }
        s.execute(
            "owner",
            op,
            json!({"query":"Walnut","budget":"100000","semantic":false}),
        )
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn new_evidence_reopens_recent_focus_without_losing_it_to_another_review() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::open(dir.path().join("db")).await.unwrap();
    let save = |memories: Value, focus_ids: Value| {
        write(
            &service,
            "capture",
            json!({
                "project_name":"Local","idempotency_key":Uuid::now_v7().to_string(),
                "memories":memories,"focus_ids":focus_ids
            }),
        )
    };
    let old = save(
        json!([{"kind":"fact","title":"Build","content":"Use Make."}]),
        json!([]),
    )
    .await;
    let review = claim(&service).await;
    service
        .maintenance_finish(id(&review), skip())
        .await
        .unwrap();
    // The next scheduler turn gives ordinary writes priority. Its lexical
    // match on the old title must leave the focus group pending.
    let other = save(
        json!([{"kind":"fact","title":"Build","content":"Check logs."}]),
        json!([]),
    )
    .await;
    let new = save(
        json!([{"kind":"fact","title":"Compilation","content":"Cargo runs locally."}]),
        old["ids"].clone(),
    )
    .await;
    assert_eq!(pending(&service).await, 3);
    let unrelated = claim(&service).await;
    assert_eq!(unrelated["anchor"], other["ids"][0]);
    assert_eq!(unrelated["memories"].as_array().unwrap().len(), 1);
    service
        .maintenance_finish(id(&unrelated), skip())
        .await
        .unwrap();
    let correction = claim(&service).await;
    let notes = correction["memories"].as_array().unwrap();
    for expected in [&old["ids"][0], &new["ids"][0]] {
        assert!(notes.iter().any(|note| note["id"] == *expected));
    }
}

#[tokio::test]
async fn focused_correction_waits_for_existing_retry_in_its_scope() {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::open(dir.path().join("db")).await.unwrap();
    let old = write(
        &service,
        "capture",
        json!({
            "idempotency_key":Uuid::now_v7().to_string(),"project_name":"Local",
            "memories":[{"kind":"fact","title":"Backups","content":"Snapshots run nightly.",
                "references":[{"path":"jobs.toml","branch":"main","hash":"aaa"}]}]
        }),
    )
    .await;
    let review = claim(&service).await;
    service.maintenance_defer(id(&review), 3600).await.unwrap();
    let ready: i64 = sqlx::query_scalar("SELECT max(due_at) FROM background_jobs")
        .fetch_one(service.pool())
        .await
        .unwrap();
    let new = write(
        &service,
        "capture",
        json!({
            "idempotency_key":Uuid::now_v7().to_string(),"project_id":old["project_id"],
            "focus_ids":[old["ids"][0]],"memories":[
                {"kind":"fact","title":"Snapshots","content":"The schedule is now hourly.",
                 "references":[{"path":"jobs.toml","branch":"main","hash":"bbb"}]},
                {"kind":"preference","title":"Layout","content":"Keep headings short."}
            ]
        }),
    )
    .await;
    let times: Vec<(Option<String>, i64)> = sqlx::query_as(
        "SELECT project_id,due_at FROM background_jobs WHERE hint_group IS NOT NULL",
    )
    .fetch_all(service.pool())
    .await
    .unwrap();
    assert_eq!(times.len(), 3);
    for (project, due) in times {
        if project.is_some() {
            assert_eq!(due, ready);
        } else {
            assert!(due < ready);
        }
    }
    // Advance only expired project tickets, without the global run action.
    sqlx::query(
        "UPDATE background_jobs SET due_at=unixepoch() WHERE project_id IS NOT NULL AND due_at=?",
    )
    .bind(ready)
    .execute(service.pool())
    .await
    .unwrap();
    let review = service.maintenance_next(110_000).await.unwrap().unwrap();
    let notes = review["memories"].as_array().unwrap();
    for expected in [&old["ids"][0], &new["ids"][0]] {
        assert!(notes.iter().any(|note| note["id"] == *expected));
    }
    assert!(notes.iter().all(|note| note["id"] != new["ids"][1]));

    let replacement = json!({"actions":[{
        "action":"link","source":new["ids"][0],"target":old["ids"][0],
        "relation":"supersedes","reason":"Confirmed schedule change"
    }]});
    service
        .maintenance_finish(id(&review), replacement)
        .await
        .unwrap();
    let result = write(
        &service,
        "search",
        json!({
            "project":old["project_id"],"query":"snapshots","include_references":true
        }),
    )
    .await;
    assert_eq!(result["results"].as_array().unwrap().len(), 1);
    assert_eq!(result["results"][0]["id"], new["ids"][0]);
    assert_eq!(result["results"][0]["references"][0]["hash"], "bbb");
    let prior = write(&service, "memories.get", json!({"id":old["ids"][0]})).await;
    assert_eq!(prior["status"], "superseded");
    assert_eq!(prior["references"][0]["hash"], "aaa");
}

async fn correction(s: &Service, old: &Value) -> Value {
    write(
        s,
        "capture",
        json!({
            "idempotency_key":Uuid::now_v7().to_string(),
            "project_id":old["project_id"], "focus_ids":[old["ids"][0]],
            "memories":[{"title":"Schedule","kind":"fact","content":"The job now runs hourly."}]
        }),
    )
    .await
}

#[tokio::test]
async fn newer_correction_blocks_mutations_on_the_old_lease_but_keeps_other_work() {
    for skip_only in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Service::open(dir.path().join("db")).await.unwrap();
        let old = capture(&s, "Local").await;
        let (target, other) = (&old["ids"][0], &old["ids"][1]);
        let lease = claim(&s).await;
        let new = correction(&s, &old).await;
        for mut action in [
            json!({"action":"archive","source":target}),
            json!({"action":"merge","source":target,"target":other}),
            json!({"action":"update","source":target,"content":"Revise this entry."}),
            json!({"action":"link","source":other,"target":target,"relation":"supersedes"}),
            json!({"action":"link","source":target,"target":other,"relation":"supersedes"}),
        ] {
            action["reason"] = json!("Earlier evidence");
            let err = s
                .maintenance_finish(id(&lease), json!({"actions":[action]}))
                .await
                .unwrap_err();
            assert_eq!(err.status, 412);
        }
        let proposal = if skip_only {
            skip()
        } else {
            json!({"actions":[{
                "action":"update","source":other,"content":"Check logs before restore.",
                "reason":"Clarification"
            }]})
        };
        let result = s.maintenance_finish(id(&lease), proposal).await.unwrap();
        assert_eq!(result["applied"], usize::from(!skip_only));
        assert_eq!(pending(&s).await, 2);
        let review = claim(&s).await;
        let notes = review["memories"].as_array().unwrap();
        assert!(
            notes
                .iter()
                .any(|m| m["id"] == *target && m["revision"] == 1)
        );
        assert!(notes.iter().any(|m| m["id"] == new["ids"][0]));
    }
}

#[tokio::test]
async fn repeated_focus_only_hints_preserve_outstanding_correction_peers() {
    let dir = tempfile::tempdir().unwrap();
    let s = Service::open(dir.path().join("db")).await.unwrap();
    let old = capture(&s, "Local").await;
    let new = correction(&s, &old).await;
    let target = &old["ids"][0];
    for _ in 0..2 {
        write(
            &s,
            "capture",
            json!({
                "idempotency_key":Uuid::now_v7().to_string(),
                "focus_ids":[target],"memories":[]
            }),
        )
        .await;
    }
    let peers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM background_jobs
        WHERE hint_group=(SELECT hint_group FROM background_jobs WHERE memory_id=?)",
    )
    .bind(target.as_str())
    .fetch_one(s.pool())
    .await
    .unwrap();
    assert_eq!(peers, 2);
    let review = claim(&s).await;
    let notes = review["memories"].as_array().unwrap();
    assert!(notes.iter().any(|m| m["id"] == *target));
    assert!(notes.iter().any(|m| m["id"] == new["ids"][0]));
}

#[tokio::test]
async fn incomplete_focus_group_protects_the_old_note_even_on_anchor_only_fallback() {
    for unsafe_peer in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let s = Service::open(dir.path().join("db")).await.unwrap();
        let old = capture(&s, "Local").await;
        let target = &old["ids"][0];
        let new = correction(&s, &old).await;
        if unsafe_peer {
            write(
                &s,
                "memories.update",
                json!({
                    "id":new["ids"][0],"expected_revision":1,"summary":"Authorization: fixture"
                }),
            )
            .await;
        } else {
            sqlx::query(
                "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap,failures)
                VALUES(?,'tiny',1,1)",
            )
            .bind(target.as_str())
            .execute(s.pool())
            .await
            .unwrap();
        }
        s.maintenance_control("run").await.unwrap();
        sqlx::query("UPDATE background_jobs SET due_at=0 WHERE memory_id=?")
            .bind(target.as_str())
            .execute(s.pool())
            .await
            .unwrap();
        let lease = s
            .maintenance_next_for(110_000, "tiny")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lease["anchor"], *target);
        assert!(
            lease["memories"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["id"] != new["ids"][0])
        );
        for mut action in [
            json!({"action":"archive","source":target}),
            json!({"action":"update","source":target,"content":"A premature revision."}),
        ] {
            action["reason"] = json!("Partial evidence");
            let err = s
                .maintenance_finish(id(&lease), json!({"actions":[action]}))
                .await
                .unwrap_err();
            assert_eq!(err.code, "protected_change");
        }
        s.maintenance_finish(id(&lease), skip()).await.unwrap();
        let peers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM background_jobs
            WHERE due_at IS NOT NULL AND hint_group IS NOT NULL",
        )
        .fetch_one(s.pool())
        .await
        .unwrap();
        assert_eq!(peers, 2);
    }
}

async fn focus_pair(s: &Service) -> (Value, Value) {
    let a = write(
        s,
        "capture",
        json!({
            "idempotency_key":Uuid::now_v7().to_string(),"project_name":"Local",
            "memories":[{"title":"Build","kind":"fact","content":"Use Make."}]
        }),
    )
    .await;
    let b = write(
        s,
        "capture",
        json!({
            "idempotency_key":Uuid::now_v7().to_string(),"project_id":a["project_id"],
            "focus_ids":a["ids"],"memories":[
                {"title":"Compile","kind":"fact","content":"Use Cargo."},
                {"title":"Style","kind":"preference","content":"Prefer headings."}
            ]
        }),
    )
    .await;
    (a, b)
}

async fn shared_ticket(s: &Service) -> (String, i64, i64) {
    sqlx::query_as(
        "SELECT hint_group,due_at,generation FROM background_jobs WHERE project_id IS NULL",
    )
    .fetch_one(s.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn overlapping_corrections_regroup_the_whole_project_group_and_invalidate_old_archive() {
    for in_flight in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let s = Service::open(dir.path().join("db")).await.unwrap();
        let (a, b) = focus_pair(&s).await;
        let old = &a["ids"][0];
        let lease = if in_flight {
            sqlx::query("UPDATE background_jobs SET due_at=0 WHERE project_id IS NOT NULL")
                .execute(s.pool())
                .await
                .unwrap();
            let review = s.maintenance_next(110_000).await.unwrap().unwrap();
            assert_eq!(review["memories"].as_array().unwrap().len(), 2);
            Some(review)
        } else {
            // Only A has a long cooldown. C focuses B, never A directly.
            sqlx::query("UPDATE background_jobs SET due_at=unixepoch()+3600 WHERE memory_id=?")
                .bind(old.as_str())
                .execute(s.pool())
                .await
                .unwrap();
            None
        };
        let untouched = shared_ticket(&s).await;
        let (generation, latest): (i64, i64) = sqlx::query_as(
            "SELECT max(generation),max(due_at) FROM background_jobs WHERE project_id IS NOT NULL",
        )
        .fetch_one(s.pool())
        .await
        .unwrap();
        let c = correction(&s, &b).await;
        let rows: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT hint_group,due_at,generation FROM background_jobs WHERE project_id IS NOT NULL",
        )
        .fetch_all(s.pool())
        .await
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .all(|(g, d, v)| *g == rows[0].0 && *d == rows[0].1 && *v > generation)
        );
        if let Some(lease) = lease {
            let err = s
                .maintenance_finish(
                    id(&lease),
                    json!({"actions":[{
                        "action":"archive","source":old,"reason":"Old assessment"
                    }]}),
                )
                .await
                .unwrap_err();
            assert_eq!(err.status, 412);
            s.maintenance_defer(id(&lease), 86_400).await.unwrap();
        } else {
            assert_eq!(rows[0].1, latest);
        }
        assert_eq!(shared_ticket(&s).await, untouched);
        sqlx::query(
            "UPDATE background_jobs SET due_at=0 WHERE project_id IS NOT NULL AND due_at=?",
        )
        .bind(rows[0].1)
        .execute(s.pool())
        .await
        .unwrap();
        let review = s.maintenance_next(110_000).await.unwrap().unwrap();
        let notes = review["memories"].as_array().unwrap();
        assert_eq!(notes.len(), 3);
        for expected in [old, &b["ids"][0], &c["ids"][0]] {
            assert!(notes.iter().any(|note| note["id"] == *expected));
        }
    }
}

#[tokio::test]
async fn partial_review_retries_all_pending_peers_together_without_shortening_backoff() {
    for defer in [false, true] {
        for cooldown in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let s = Service::open(dir.path().join("db")).await.unwrap();
            let (a, b) = focus_pair(&s).await;
            let untouched = shared_ticket(&s).await;
            sqlx::query(
                "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap,failures)
                VALUES(?,'tiny',1,1)",
            )
            .bind(a["ids"][0].as_str())
            .execute(s.pool())
            .await
            .unwrap();
            sqlx::query(
                "UPDATE background_jobs SET due_at=CASE WHEN memory_id=? THEN 0
                WHEN ? THEN unixepoch()+172800 ELSE 1 END WHERE project_id IS NOT NULL",
            )
            .bind(a["ids"][0].as_str())
            .bind(cooldown)
            .execute(s.pool())
            .await
            .unwrap();
            let prior: i64 = sqlx::query_scalar(
                "SELECT max(due_at) FROM background_jobs WHERE project_id IS NOT NULL",
            )
            .fetch_one(s.pool())
            .await
            .unwrap();
            let review = s
                .maintenance_next_for(110_000, "tiny")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(review["memories"].as_array().unwrap().len(), 1);
            if defer {
                s.maintenance_defer(id(&review), 3600).await.unwrap();
            } else {
                s.maintenance_finish(id(&review), skip()).await.unwrap();
            }
            let times: Vec<i64> = sqlx::query_scalar(
                "SELECT due_at FROM background_jobs WHERE project_id IS NOT NULL",
            )
            .fetch_all(s.pool())
            .await
            .unwrap();
            assert_eq!(times.len(), 2);
            assert_eq!(times[0], times[1]);
            assert!(times[0] > 1);
            if cooldown {
                assert_eq!(times[0], prior);
            }
            assert_eq!(shared_ticket(&s).await, untouched);
            // Simulate expiry of just this deadline. A normal window can
            // now lease both records without a global queue reset.
            sqlx::query(
                "UPDATE background_jobs SET due_at=0 WHERE project_id IS NOT NULL AND due_at=?",
            )
            .bind(times[0])
            .execute(s.pool())
            .await
            .unwrap();
            let full = s.maintenance_next(110_000).await.unwrap().unwrap();
            let notes = full["memories"].as_array().unwrap();
            assert_eq!(notes.len(), 2);
            for expected in [&a["ids"][0], &b["ids"][0]] {
                assert!(notes.iter().any(|note| note["id"] == *expected));
            }
        }
    }
}
