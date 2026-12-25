use super::*;

const PATH: &str = "/graph/overview";

#[tokio::test]
async fn overview_requires_graph_access_and_rejects_bad_queries() {
    let f = Fixture::new().await;
    f.send("GET", PATH, "", Value::Null, &[], 401).await;
    let credential = f
        .owner("POST", "/admin/credentials", json!({"name":"reader"}))
        .await;
    let token = credential["token"].as_str().unwrap();
    let (_, empty) = f.send("GET", PATH, token, Value::Null, &[], 200).await;
    assert_eq!(empty, json!({"nodes":[],"edges":[],"next_cursor":null}));

    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    let get = &doc["paths"]["/api/1.0/graph/overview"]["get"];
    assert_eq!(
        get["security"],
        doc["paths"]["/api/1.0/graph"]["get"]["security"]
    );
    assert_eq!(get["parameters"].as_array().unwrap().len(), 1);
    assert_eq!(get["parameters"][0]["name"], "cursor");

    let a = anki_domain::new_id("mem");
    let b = anki_domain::new_id("mem");
    for query in [
        "project=all".into(),
        "all_projects=true".into(),
        "limit=20".into(),
        "cursor=".into(),
        "cursor=n.mem_bad".into(),
        format!("cursor=n.{a}&cursor=n.{b}"),
        format!("cursor=e.{a}.{b}"),
        format!("cursor=e.{a}.{b}.unknown"),
        format!("cursor=e.{a}.{a}.related_to"),
        format!("cursor=e.{a}.{b}.related_to.extra"),
        format!("cursor={}", "x".repeat(1024)),
    ] {
        f.send(
            "GET",
            &format!("{PATH}?{query}"),
            token,
            Value::Null,
            &[],
            400,
        )
        .await;
    }
}

#[tokio::test]
async fn overview_excludes_archives_and_redirects_but_keeps_other_superseded_nodes() {
    let f = Fixture::new().await;
    let merged = f.create("Merged", "normal").await;
    let current = f.create("Current", "normal").await;
    let old = f.create("Old", "normal").await;
    let archived = f.create("Archived", "normal").await;
    f.merge(f.preview(&merged, &current).await, 200).await;
    f.owner("POST", "/relations", json!({
        "source":current,"target":old,"relation":"supersedes","source_revision":2,"target_revision":1
    })).await;
    f.send(
        "POST",
        &format!("/memories/{archived}/archive"),
        &f.owner,
        json!({}),
        &[("if-match", "\"1\"")],
        200,
    )
    .await;
    // Force incident links for both hidden kinds, even though a merge
    // normally rewires all of its source's links.
    for hidden in [&archived, &merged] {
        sqlx::query("INSERT INTO relations VALUES(?1,?2,'references'),(?2,?1,'related_to')")
            .bind(hidden)
            .bind(&current)
            .execute(f.app.service.pool())
            .await
            .unwrap();
    }
    let page = f.owner("GET", PATH, Value::Null).await;
    let focused = f
        .owner("GET", "/graph?all_projects=true", Value::Null)
        .await;
    assert_eq!(page["nodes"], focused["nodes"]);
    assert_eq!(page["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(
        page["edges"],
        json!([{"source":current,"target":old,"relation":"supersedes"}])
    );
    assert_eq!(page["next_cursor"], Value::Null);
    for hidden in [archived, merged] {
        assert!(!page.to_string().contains(&hidden));
    }
}

fn id(n: usize) -> String {
    format!("mem_00000000-0000-7000-8000-{n:012}")
}

async fn next(f: &Fixture, previous: &Value) -> Value {
    let cursor = previous["next_cursor"].as_str().unwrap();
    assert!(!cursor.is_empty());
    f.owner("GET", &format!("{PATH}?cursor={cursor}"), Value::Null)
        .await
}

#[tokio::test]
async fn overview_pages_all_scopes_and_splits_parallel_edges_without_gaps() {
    let f = Fixture::new().await;
    let pool = f.app.service.pool();
    let a = f.owner("POST", "/projects", json!({"name":"A"})).await;
    let b = f.owner("POST", "/projects", json!({"name":"B"})).await;
    sqlx::query(
        r#"WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<500)
           INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
               importance,status,revision,created_at,created_by,updated_at,updated_by)
           SELECT printf('mem_00000000-0000-7000-8000-%012d',n),'Title','','Body','fact',
               CASE n%3 WHEN 1 THEN ? WHEN 2 THEN ? END,'[]','[]','normal','active',1,
               'now','owner','now','owner' FROM seq"#,
    )
    .bind(a["id"].as_str().unwrap())
    .bind(b["id"].as_str().unwrap())
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO relations SELECT s.id,t.id,'references' FROM memories s CROSS JOIN memories t
         WHERE s.id<=? AND t.id>=?",
    )
    .bind(id(5))
    .bind(id(101))
    .execute(pool)
    .await
    .unwrap();

    let exact = f.owner("GET", PATH, Value::Null).await;
    assert_eq!(exact["next_cursor"], Value::Null);
    assert_eq!(exact["nodes"].as_array().unwrap().len(), 500);
    assert_eq!(exact["edges"].as_array().unwrap().len(), 2000);
    let project = [Value::Null, a["id"].clone(), b["id"].clone()];
    for (i, node) in exact["nodes"].as_array().unwrap().iter().enumerate() {
        let n = 500 - i;
        assert_eq!(
            node,
            &json!({"id":id(n),"title":"Title","kind":"fact",
            "project_id":project[n%3],"revision":1,"status":"active"})
        );
    }
    for (i, edge) in exact["edges"].as_array().unwrap().iter().enumerate() {
        assert_eq!(
            edge,
            &json!({"source":id(1+i/400),"target":id(101+i%400),"relation":"references"})
        );
    }

    let extra = f.create("Isolated", "normal").await;
    f.owner(
        "POST",
        "/relations",
        json!({"source":id(5),"target":id(500),"relation":"related_to"}),
    )
    .await;
    let first = f.owner("GET", PATH, Value::Null).await;
    assert_eq!(first["nodes"][0]["id"], extra);
    assert_eq!(
        &first["nodes"].as_array().unwrap()[1..],
        &exact["nodes"].as_array().unwrap()[..499]
    );
    assert_eq!(first["edges"], json!([]));
    let second = next(&f, &first).await;
    assert_eq!(second["nodes"], json!([exact["nodes"][499]]));
    assert_eq!(second["edges"], exact["edges"]);
    let last = next(&f, &second).await;
    assert_eq!(
        last,
        json!({"nodes":[],"edges":[{"source":id(5),"target":id(500),"relation":"related_to"}],"next_cursor":null})
    );

    // Later inserts and deletions before the cursor must not shift the page.
    f.create("Newer", "normal").await;
    assert_eq!(next(&f, &first).await, second);
    f.owner("DELETE", "/relations", exact["edges"][1999].clone())
        .await;
    assert_eq!(next(&f, &second).await, last);
}
