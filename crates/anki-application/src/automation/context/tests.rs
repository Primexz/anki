use super::*;
use crate::{Service, memory};

pub(super) async fn fixture() -> Result<(tempfile::TempDir, Service)> {
    let dir = tempfile::tempdir().unwrap();
    let service = Service::open(dir.path().join("fixture.db")).await?;
    sqlx::query("INSERT INTO projects VALUES('p','project','',''),('q','other','','')")
        .execute(service.pool())
        .await?;
    Ok((dir, service))
}

async fn add(db: &mut Db, mut fields: Value) -> Result<String> {
    let mut record = json!({"project_id":"p","title":"Test","content":"Body"});
    record
        .as_object_mut()
        .unwrap()
        .append(fields.as_object_mut().unwrap());
    let saved = memory::create(db, "owner", record).await?;
    Ok(saved["id"].as_str().unwrap().into())
}

fn ids(context: &Value) -> Vec<&str> {
    context["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn ranking_is_scoped_and_relations_are_closed() -> Result<()> {
    let (_dir, service) = fixture().await?;
    let pool = service.pool();
    let mut tx = pool.begin().await?;
    let anchor = add(
        &mut tx,
        json!({"title":"Build","content":"Unique build pipeline",
        "references":[{"path":"src/a.rs","symbol":"build"}],"tags":["rust"]}),
    )
    .await?;
    let hint = add(&mut tx, json!({"title":"Unindexed hint"})).await?;
    let duplicate = add(&mut tx, json!({"content":"unique  BUILD pipeline"})).await?;
    let incoming = add(&mut tx, json!({"title":"Conflict"})).await?;
    let outgoing = add(&mut tx, json!({"title":"Graph"})).await?;
    let tag = add(&mut tx, json!({"tags":["rust"]})).await?;
    let file = add(&mut tx, json!({"references":[{"path":"src/a.rs"}]})).await?;
    let symbol = add(
        &mut tx,
        json!({"references":[{"path":"src/b.rs","symbol":"build"}]}),
    )
    .await?;
    let lexical = add(&mut tx, json!({"title":"Lexical","content":"Build it"})).await?;
    let excluded = add(&mut tx, json!({"tags":["rust"]})).await?;
    let other = add(
        &mut tx,
        json!({"project_id":"q","content":"Unique build pipeline"}),
    )
    .await?;
    let shared = add(
        &mut tx,
        json!({"project_id":null,"kind":"preference","tags":["rust"]}),
    )
    .await?;
    let pinned = add(&mut tx, json!({"importance":"pinned","tags":["rust"]})).await?;
    let archived = add(&mut tx, json!({"tags":["rust"]})).await?;
    memory::mutate(
        &mut tx,
        "owner",
        "memories.archive",
        json!({"id":archived,"expected_revision":1}),
    )
    .await?;
    for (a, b, r) in [
        (&incoming, &anchor, "contradicts"),
        (&anchor, &outgoing, "depends_on"),
        (&tag, &file, "references"),
        (&shared, &anchor, "references"),
        (&anchor, &other, "references"),
        (&pinned, &anchor, "references"),
    ] {
        sqlx::query("INSERT INTO relations VALUES(?,?,?)")
            .bind(a)
            .bind(b)
            .bind(r)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    service.maintenance_control("run").await?;
    let context = assemble(
        pool,
        &anchor,
        8000,
        &HashSet::from([excluded.clone()]),
        &[
            other.clone(),
            shared.clone(),
            excluded.clone(),
            archived.clone(),
            hint.clone(),
        ],
    )
    .await?
    .unwrap();
    assert!(context.get("review_id").is_none());
    let selected = ids(&context);
    assert_eq!(selected[..2], [&anchor, &hint]);
    for id in [
        &duplicate, &incoming, &outgoing, &tag, &file, &symbol, &lexical,
    ] {
        assert!(
            selected.contains(&id.as_str()),
            "missing {id} in {selected:?}"
        );
    }
    assert_eq!(context["relations"].as_array().unwrap().len(), 3);
    for id in [&other, &shared, &excluded, &archived, &pinned] {
        assert!(!context.to_string().contains(id));
    }
    for id in [&archived, &pinned] {
        assert!(
            assemble(pool, id, 8000, &HashSet::new(), &[])
                .await?
                .is_none()
        );
    }
    let shared_only = assemble(pool, &shared, 8000, &HashSet::new(), &[anchor])
        .await?
        .unwrap();
    assert_eq!(ids(&shared_only), [shared]);
    assert_eq!(shared_only["relations"], json!([]));
    Ok(())
}

#[tokio::test]
async fn screens_unescaped_fields_and_previous_revisions() -> Result<()> {
    let (_dir, service) = fixture().await?;
    let pool = service.pool();
    let mut tx = pool.begin().await?;
    let anchor = add(&mut tx, json!({"content":"Earlier decision"})).await?;
    let moved = add(&mut tx, json!({"project_id":"q","content":"PRIVATE_OTHER"})).await?;
    let old = add(&mut tx, json!({"content":"Authorization: fixture"})).await?;
    for id in [&anchor, &moved, &old] {
        memory::mutate(
            &mut tx,
            "owner",
            "memories.update",
            json!({"id":id,"expected_revision":1,"content":"Current","project_id":"p"}),
        )
        .await?;
    }
    let mut unsafe_ids = Vec::new();
    for fields in [
        json!({"title":"User: copied"}),
        json!({"summary":"Authorization: fixture"}),
        json!({"content":format!("{}\nCookie: sid=fixture","x".repeat(9000))}),
        json!({"tags":["glpat-0123456789abcdef"]}),
        json!({"tags":["AKIA0123456789ABCDEF"]}),
        json!({"references":[{"path":"lib.rs","symbol":"password=short"}]}),
    ] {
        unsafe_ids.push(add(&mut tx, fields).await?);
    }
    tx.commit().await?;
    service.maintenance_control("run").await?;
    for id in &unsafe_ids {
        assert!(
            assemble(pool, id, 32000, &HashSet::new(), &[])
                .await?
                .is_none()
        );
    }
    let context = assemble(pool, &anchor, 32000, &HashSet::new(), &unsafe_ids)
        .await?
        .unwrap();
    assert_eq!(ids(&context).len(), 3);
    assert_eq!(context["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(context["revisions"][0]["content"], "Earlier decision");
    assert!(!context.to_string().contains("PRIVATE_OTHER"));
    assert!(!context.to_string().contains("fixture"));
    Ok(())
}

#[tokio::test]
async fn budget_paginates_and_preserves_full_markdown() -> Result<()> {
    let (_dir, service) = fixture().await?;
    let pool = service.pool();
    let mut tx = pool.begin().await?;
    let md = "## Section\n```rust\nlet a = \"🌎水\";\n```\n".repeat(250);
    let anchor = add(
        &mut tx,
        json!({"title":"Anchor","content":md,"tags":["topic"]}),
    )
    .await?;
    let mut excluded = HashSet::new();
    for i in 0..280 {
        let id = add(
            &mut tx,
            json!({"title":format!("Title{i}"),"content":format!("item {i}"),"tags":["topic"]}),
        )
        .await?;
        if i < 130 {
            excluded.insert(id);
        }
    }
    tx.commit().await?;
    service.maintenance_control("run").await?;
    assert!(
        assemble(pool, &anchor, 100, &excluded, &[])
            .await?
            .is_none()
    );
    for budget in [5000, 32000] {
        let context = assemble(pool, &anchor, budget, &excluded, &[])
            .await?
            .unwrap();
        assert_eq!(context["memories"][0]["content"], md);
        assert!(context.to_string().len() + 64 <= budget * 3);
        assert!(ids(&context).iter().all(|id| !excluded.contains(*id)));
        if budget == 32000 {
            assert_eq!(ids(&context).len(), 151);
        } else {
            assert!((2..151).contains(&ids(&context).len()));
        }
    }
    Ok(())
}

#[tokio::test]
async fn completed_neighbors_are_evidence_but_retries_are_not() -> Result<()> {
    let (_dir, service) = fixture().await?;
    let pool = service.pool();
    let mut tx = pool.begin().await?;
    let anchor = add(&mut tx, json!({})).await?;
    let complete = add(&mut tx, json!({})).await?;
    let retry = add(&mut tx, json!({})).await?;
    sqlx::query("UPDATE background_jobs SET due_at=0 WHERE memory_id=?")
        .bind(&anchor)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE background_jobs SET due_at=NULL,pending_at=NULL,reviewed_at=unixepoch(),
        reviewed_revision=1,reviewed_graph=0 WHERE memory_id=?",
    )
    .bind(&complete)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE background_jobs SET due_at=unixepoch()+3600 WHERE memory_id=?")
        .bind(&retry)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let context = assemble(pool, &anchor, 8000, &HashSet::new(), &[retry])
        .await?
        .unwrap();
    assert_eq!(ids(&context), [anchor, complete]);
    Ok(())
}

#[tokio::test]
async fn no_progress_stops_a_common_tag_and_later_anchors_wrap() -> Result<()> {
    let (_dir, service) = fixture().await?;
    let pool = service.pool();
    let mut tx = pool.begin().await?;
    let first = add(
        &mut tx,
        json!({"title":"Alpha","content":"cat","tags":["topic"]}),
    )
    .await?;
    for i in 0..400 {
        add(
            &mut tx,
            json!({"project_id": if i%2==0 {"p"} else {"q"},
            "title":format!("Oversized {i}"),"content":"x".repeat(900),"tags":["topic"]}),
        )
        .await?;
    }
    let last = add(
        &mut tx,
        json!({"title":"Omega","content":"dog","tags":["topic"]}),
    )
    .await?;
    tx.commit().await?;
    service.maintenance_control("run").await?;
    let start = assemble(pool, &first, 320, &HashSet::new(), &[])
        .await?
        .unwrap();
    assert_eq!(ids(&start), [&first]);
    let end = assemble(pool, &last, 320, &HashSet::new(), &[])
        .await?
        .unwrap();
    assert_eq!(ids(&end), [last, first]);
    Ok(())
}

#[tokio::test]
async fn overflow_retry_uses_the_original_window_only_for_the_complete_anchor() -> Result<()> {
    let (_dir, service) = fixture().await?;
    let pool = service.pool();
    let mut tx = pool.begin().await?;
    let anchor = add(&mut tx, json!({"content":"previous".repeat(150)})).await?;
    let neighbor = add(&mut tx, json!({})).await?;
    let unsafe_id = add(&mut tx, json!({"summary":"Authorization: fixture"})).await?;
    let body = "# Markdown\nRetain all details.\n".repeat(600);
    memory::mutate(
        &mut tx,
        "owner",
        "memories.update",
        json!({"id":anchor,"expected_revision":1,"content":body}),
    )
    .await?;
    sqlx::query("INSERT INTO relations VALUES(?,?,'depends_on')")
        .bind(&anchor)
        .bind(&neighbor)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    service.maintenance_control("run").await?;
    let full = assemble(pool, &anchor, 8000, &HashSet::new(), &[])
        .await?
        .unwrap();
    assert_eq!(ids(&full).len(), 2);
    assert_eq!(full["revisions"].as_array().unwrap().len(), 1);
    assert!(assemble_anchor(pool, &anchor, 4000).await?.is_none());
    assert!(assemble_anchor(pool, &unsafe_id, 8000).await?.is_none());
    let retry = assemble_anchor(pool, &anchor, 8000).await?.unwrap();
    assert_eq!(
        retry,
        json!({"anchor":anchor,"memories":[full["memories"][0]],
        "relations":[],"revisions":[]})
    );
    assert_eq!(retry["memories"][0]["content"], body);
    Ok(())
}
