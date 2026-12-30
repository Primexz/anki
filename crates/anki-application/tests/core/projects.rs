use super::*;

async fn project(s: &Service, name: &str) -> Value {
    run(s, "projects.create", json!({"name":name})).await["id"].clone()
}

async fn add(s: &Service, project: &Value, title: &str) -> Value {
    let mut m = new(title);
    m["project_id"] = project.clone();
    run(s, "memories.create", m).await["id"].clone()
}

async fn preview(s: &Service, id: &Value) -> Value {
    run(s, "projects.deletion_preview", json!({"id":id})).await
}

fn confirm(snapshot: &Value) -> Value {
    json!({"id":snapshot["id"],"confirm_name":snapshot["name"],"preview_token":snapshot["preview_token"]})
}

async fn rejected(s: &Service, op: &str, body: Value, status: u16, code: &str) {
    let err = s.execute("owner", op, body).await.unwrap_err();
    assert_eq!((err.status, err.code.as_str()), (status, code), "{err}");
}

#[tokio::test]
async fn management_requires_owner_and_rename_preserves_project_identity() {
    let (_temp, s) = setup().await;
    let id = project(&s, "SecretProject").await;
    project(&s, "Taken").await;
    let memory = add(&s, &id, "Stable").await;
    let before = run(&s, "memories.get", json!({"id":memory})).await;
    for op in [
        "projects.rename",
        "projects.deletion_preview",
        "projects.delete",
    ] {
        let err = s
            .execute("agent:test", op, json!({"actor":"owner"}))
            .await
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (403, "forbidden"));
    }
    let rename = |name: &str| json!({"id":id,"expected_name":"SecretProject","name":name});
    for name in [" ", "bad\nname", &"é".repeat(65)] {
        rejected(&s, "projects.rename", rename(name), 400, "invalid_request").await;
    }
    rejected(
        &s,
        "projects.rename",
        rename("password=abcdefghijkl"),
        422,
        "secret_detected",
    )
    .await;
    rejected(&s, "projects.rename", rename("TAKEN"), 409, "conflict").await;
    let snapshot = preview(&s, &id).await;
    let renamed = run(&s, "projects.rename", rename("  secretproject ")).await;
    assert_eq!(renamed, json!({"id":id,"name":"secretproject"}));
    rejected(&s, "projects.rename", rename("Other"), 409, "conflict").await;
    rejected(
        &s,
        "projects.delete",
        confirm(&snapshot),
        409,
        "stale_preview",
    )
    .await;
    assert_eq!(run(&s, "memories.get", json!({"id":memory})).await, before);
    let events = run(&s, "activity", json!({"project":id})).await;
    let latest = &events["events"][0];
    assert_eq!(latest["operation"], "projects.rename");
    assert_eq!(latest["details"], json!({"projects":[id]}));
    assert_eq!(latest["resource_id"], id);
    assert_eq!(run(&s, "activity", json!({})).await["events"], json!([]));
}

#[tokio::test]
async fn deletion_preview_tracks_membership_revisions_and_recreated_graph_edges() {
    let (_temp, s) = setup().await;
    let id = project(&s, "Project").await;
    let old = preview(&s, &id).await;
    let a = add(&s, &id, "One").await;
    rejected(&s, "projects.delete", confirm(&old), 409, "stale_preview").await;
    let first = preview(&s, &id).await;
    let shared = create(&s, "Other").await;
    assert_eq!(preview(&s, &id).await, first);
    run(&s, "memories.purge", json!({"id":a,"expected_revision":1})).await;
    let b = add(&s, &id, "Two").await;
    let second = preview(&s, &id).await;
    assert_eq!(first["counts"], second["counts"]);
    rejected(&s, "projects.delete", confirm(&first), 409, "stale_preview").await;
    run(
        &s,
        "memories.update",
        json!({"id":b, "expected_revision":1, "content":"Changed"}),
    )
    .await;
    rejected(
        &s,
        "projects.delete",
        confirm(&second),
        409,
        "stale_preview",
    )
    .await;
    edge(&s, &b, &shared, "references").await;
    let linked = preview(&s, &id).await;
    run(
        &s,
        "relations.delete",
        json!({"source":b,"target":shared,"relation":"references"}),
    )
    .await;
    edge(&s, &b, &shared, "references").await;
    rejected(
        &s,
        "projects.delete",
        confirm(&linked),
        409,
        "stale_preview",
    )
    .await;
    let current = preview(&s, &id).await;
    for name in ["project", "Project ", " Project"] {
        let mut wrong = confirm(&current);
        wrong["confirm_name"] = json!(name);
        rejected(&s, "projects.delete", wrong, 400, "invalid_request").await;
    }
    assert_eq!(preview(&s, &id).await, current);
}

#[tokio::test]
async fn deletion_rolls_back_then_cascades_through_chains_indexes_and_leases() {
    let (_temp, s) = setup().await;
    let id = project(&s, "Shared").await;
    let other = project(&s, "Other").await;
    let a = add(&s, &id, "Neverrecalled").await;
    let b = add(&s, &id, "Middle").await;
    let c = add(&s, &id, "Final").await;
    let archived = add(&s, &id, "Archived").await;
    let old = add(&s, &id, "Old").await;
    run(
        &s,
        "memories.archive",
        json!({"id":archived,"expected_revision":1}),
    )
    .await;
    run(&s, "maintenance.merge", merge(&s, &a, &b).await).await;
    let mut request = preview_request(&b, &c);
    request["source_revision"] = json!(2);
    let merge_preview = run(&s, "maintenance.merge", request).await;
    run(&s, "maintenance.merge", apply_request(&merge_preview)).await;
    run(&s, "relations.create", supersedes(&c, &old, 2, 1)).await;
    let shared = create(&s, "Shared neighbor").await;
    let keep = add(&s, &other, "Survivor").await;
    edge(&s, &shared, &c, "references").await;
    edge(&s, &c, &keep, "related_to").await;
    edge(&s, &shared, &keep, "depends_on").await;
    let neighbors = run(&s, "memories.get", json!({"id":keep})).await;
    let pool = s.pool();
    sqlx::query("UPDATE background_jobs SET due_at=0 WHERE memory_id=?")
        .bind(c.as_str())
        .execute(pool)
        .await
        .unwrap();
    let review = s.maintenance_next(16_000).await.unwrap().unwrap();
    let lease = review["review_id"].as_str().unwrap();
    sqlx::query(
        "INSERT INTO maintenance_input_limits(memory_id,config_id,input_cap) VALUES(?,'test',128)",
    )
    .bind(c.as_str())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO maintenance_reviews(review_id,actor,claim_hash,expires_at,assignments)
        VALUES('legacy','owner',zeroblob(32),9999999999,json_array(json_object('ids',json_array(?)))),
              ('unrelated','owner',zeroblob(32),9999999999,json_array(json_object('ids',json_array(?))))")
        .bind(archived.as_str()).bind(keep.as_str()).execute(pool).await.unwrap();
    sqlx::query(
        "INSERT INTO maintenance_locks VALUES(?,'legacy',9999999999),(?,'unrelated',9999999999)",
    )
    .bind(shared.as_str())
    .bind(keep.as_str())
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql("INSERT INTO embedding_vectors SELECT section_id,revision,'fixture',1,zeroblob(1536) FROM search_sections;
        INSERT OR IGNORE INTO embedding_jobs(section_id,revision,model,generation)
        SELECT section_id,revision,'fixture',1 FROM search_sections;
        CREATE TRIGGER reject_project_delete BEFORE INSERT ON activity WHEN NEW.operation='projects.delete'
        BEGIN SELECT RAISE(ABORT,'rollback fixture'); END;")
        .execute(pool).await.unwrap();
    let snapshot = preview(&s, &id).await;
    let counts = json!({"active":1,"archived":1,"superseded":3,"total":5});
    assert_eq!(snapshot["counts"], counts);
    let events = run(&s, "activity", json!({"all_projects":true})).await;
    rejected(
        &s,
        "projects.delete",
        confirm(&snapshot),
        500,
        "internal_error",
    )
    .await;
    assert_eq!(preview(&s, &id).await, snapshot);
    assert_eq!(run(&s, "memories.get", json!({"id":a})).await["id"], c);
    assert_eq!(
        run(&s, "activity", json!({"all_projects":true})).await,
        events
    );
    assert_eq!(sqlx::query_as::<_,(i64,i64,i64)>("SELECT (SELECT count(*) FROM maintenance_locks),
        (SELECT count(*) FROM background_reviews),(SELECT count(*) FROM search_fts WHERE search_fts MATCH 'Neverrecalled')")
        .fetch_one(pool).await.unwrap(), (3,1,1));
    sqlx::query("DROP TRIGGER reject_project_delete")
        .execute(pool)
        .await
        .unwrap();
    let result = run(&s, "projects.delete", confirm(&snapshot)).await;
    assert_eq!(result, json!({"id":id,"deleted":true,"counts":counts}));
    assert_eq!(
        s.maintenance_finish(lease, json!({"actions":[]}))
            .await
            .unwrap_err()
            .status,
        404
    );
    assert_eq!(run(&s, "memories.get", json!({"id":keep})).await, neighbors);
    assert_eq!(
        run(&s, "memories.get", json!({"id":shared})).await["revision"],
        1
    );
    assert_eq!(
        run(&s, "projects.list", json!({})).await["projects"],
        json!([{"id":other,"name":"Other"}])
    );
    let remaining: (i64, i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM memories),(SELECT count(*) FROM memory_revisions),
            (SELECT count(*) FROM redirects),(SELECT count(*) FROM merges),
            (SELECT count(*) FROM relations),(SELECT count(*) FROM maintenance_input_limits),
            (SELECT count(*) FROM background_jobs),(SELECT count(*) FROM background_reviews)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(remaining, (2, 2, 0, 0, 1, 0, 1, 0));
    let state: (String, String, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT group_concat(review_id) FROM maintenance_reviews),
            (SELECT group_concat(review_id) FROM maintenance_locks),
            (SELECT count(*) FROM search_fts WHERE search_fts MATCH 'Neverrecalled'),
            (SELECT count(*) FROM search_sections),(SELECT count(*) FROM embedding_vectors),
            (SELECT count(*) FROM embedding_jobs)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(state, ("unrelated".into(), "unrelated".into(), 0, 4, 4, 4));
    assert!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(pool)
            .await
            .unwrap()
            .is_empty()
    );
    let after = run(&s, "activity", json!({"all_projects":true})).await;
    let (deleted, prior) = after["events"].as_array().unwrap().split_first().unwrap();
    assert_eq!(prior, events["events"].as_array().unwrap());
    assert_eq!(deleted["operation"], "projects.delete");
    assert_eq!(deleted["resource_id"], id);
    assert_eq!(deleted["details"], json!({"projects":[id],"counts":counts}));
    for scope in [json!({}), json!({"project":other})] {
        assert!(
            !run(&s, "activity", scope)
                .await
                .to_string()
                .contains(id.as_str().unwrap())
        );
    }
}

#[tokio::test]
async fn incoming_redirect_blocks_deletion_but_a_moved_target_can_survive() {
    let (_temp, s) = setup().await;
    let p = project(&s, "Original").await;
    let q = project(&s, "Moved").await;
    let a = add(&s, &p, "Source").await;
    let b = add(&s, &p, "Target").await;
    run(&s, "maintenance.merge", merge(&s, &a, &b).await).await;
    let target = run(
        &s,
        "memories.update",
        json!({"id":b,"project_id":q,"expected_revision":2}),
    )
    .await;
    let blocked = preview(&s, &q).await;
    rejected(&s, "projects.delete", confirm(&blocked), 409, "conflict").await;
    assert_eq!(run(&s, "memories.get", json!({"id":a})).await["id"], b);
    run(&s, "projects.delete", confirm(&preview(&s, &p).await)).await;
    assert_eq!(run(&s, "memories.get", json!({"id":b})).await, target);
    rejected(&s, "memories.get", json!({"id":a}), 404, "not_found").await;
    let audit = run(&s, "activity", json!({"all_projects":true})).await;
    assert_eq!(audit["events"][1]["operation"], "maintenance.finalize");
    assert_eq!(audit["events"][1]["details"]["projects"], json!([p, q]));
}

#[tokio::test]
async fn independent_writers_cannot_rename_or_add_to_a_deleted_snapshot() {
    let (temp, s) = setup().await;
    let other = Service::open(temp.path().join("anki.db")).await.unwrap();
    let id = project(&s, "Before").await;
    let rename = |name: &str| json!({"id":id,"name":name,"expected_name":"Before"});
    let (first, second) = tokio::join!(
        s.execute("owner", "projects.rename", rename("One")),
        other.execute("owner", "projects.rename", rename("Two"))
    );
    match (first, second) {
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => assert_eq!(e.status, 409),
        results => panic!("unexpected rename results {results:?}"),
    }
    let snapshot = preview(&s, &id).await;
    let mut pending = new("Concurrent");
    pending["project_id"] = id.clone();
    let (delete, create) = tokio::join!(
        s.execute("owner", "projects.delete", confirm(&snapshot)),
        other.execute("owner", "memories.create", pending)
    );
    match (delete, create) {
        (Ok(_), Err(e)) => assert_eq!(e.status, 404),
        (Err(e), Ok(created)) => {
            assert_eq!(e.code, "stale_preview");
            assert_eq!(
                run(&s, "memories.get", json!({"id":created["id"]})).await,
                created
            );
        }
        results => panic!("unexpected deletion results {results:?}"),
    }
}

#[tokio::test]
async fn historical_restore_only_keeps_the_current_scope_by_explicit_choice() {
    let (_temp, s) = setup().await;
    let original = project(&s, "Original").await;
    let destination = project(&s, "Moved").await;
    let mut moved = Vec::new();
    for scope in [destination, Value::Null] {
        let id = add(&s, &original, "Original title").await;
        let current = run(
            &s,
            "memories.update",
            json!({
                "id":id,"expected_revision":1,"title":"Updated","project_id":scope
            }),
        )
        .await;
        moved.push(current);
    }
    run(
        &s,
        "projects.delete",
        confirm(&preview(&s, &original).await),
    )
    .await;
    project(&s, "Original").await;
    for current in moved {
        let id = &current["id"];
        let mut restore = json!({"id":id,"expected_revision":2,"revision":1});
        rejected(
            &s,
            "memories.restore",
            restore.clone(),
            409,
            "restore_project_missing",
        )
        .await;
        restore["keep_current_project"] = json!(false);
        rejected(
            &s,
            "memories.restore",
            restore.clone(),
            409,
            "restore_project_missing",
        )
        .await;
        assert_eq!(run(&s, "memories.get", json!({"id":id})).await, current);
        restore["keep_current_project"] = json!(true);
        restore["expected_revision"] = json!(1);
        rejected(
            &s,
            "memories.restore",
            restore.clone(),
            412,
            "revision_conflict",
        )
        .await;
        restore["expected_revision"] = json!(2);
        let restored = run(&s, "memories.restore", restore).await;
        assert_eq!(restored["project_id"], current["project_id"]);
        assert_eq!(restored["title"], "Original title");
        assert_eq!(restored["revision"], 3);
    }
    let existing = project(&s, "Existing").await;
    let id = add(&s, &existing, "Existing history").await;
    run(
        &s,
        "memories.update",
        json!({"id":id,"expected_revision":1,"project_id":null}),
    )
    .await;
    let restored = run(
        &s,
        "memories.restore",
        json!({"id":id,"expected_revision":2,"revision":1}),
    )
    .await;
    assert_eq!(restored["project_id"], existing);
}

#[tokio::test]
async fn deleting_a_project_preserves_unrelated_leases_and_completed_receipts() {
    let (_temp, s) = setup().await;
    let p = project(&s, "To delete").await;
    let q = project(&s, "Unaffected").await;
    let gone = add(&s, &p, "Reviewed").await;
    let skip = json!({"actions":[{"action":"skip","reason":"Already correct"}]});
    s.maintenance_control("run").await.unwrap();
    let done = s.maintenance_next(16_000).await.unwrap().unwrap();
    let done_id = done["review_id"].as_str().unwrap();
    let receipt = s.maintenance_finish(done_id, skip.clone()).await.unwrap();
    add(&s, &q, "Unrelated").await;
    s.maintenance_control("run").await.unwrap();
    let pending = s.maintenance_next(16_000).await.unwrap().unwrap();
    let pending_id = pending["review_id"].as_str().unwrap();

    // A prior scope change or expired lock can leave a pending version tuple
    // as the only evidence that this other assignment is affected.
    let anchor = create(&s, "Surviving participant").await;
    sqlx::query(
        "INSERT INTO background_reviews(review_id,anchor,project_id,generation,versions,expires_at)
        VALUES('stale',?,NULL,1,json_array(json_object('id',?,'revision',1,'graph',0)),9999999999)",
    )
    .bind(anchor.as_str())
    .bind(gone.as_str())
    .execute(s.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO maintenance_locks VALUES(?,'stale',9999999999)")
        .bind(anchor.as_str())
        .execute(s.pool())
        .await
        .unwrap();
    run(&s, "projects.delete", confirm(&preview(&s, &p).await)).await;
    let after: (i64,String) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM background_reviews),group_concat(review_id) FROM maintenance_locks"
    ).fetch_one(s.pool()).await.unwrap();
    assert_eq!(after, (2, pending_id.to_owned()));
    assert_eq!(
        s.maintenance_finish(done_id, skip.clone()).await.unwrap(),
        receipt
    );
    assert_eq!(
        s.maintenance_finish(pending_id, skip).await.unwrap(),
        receipt
    );
}
