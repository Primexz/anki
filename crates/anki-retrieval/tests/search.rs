use anki_retrieval::{
    SearchRequest, index, init, reindex, remove, search, search_candidates, search_typed,
};
use serde_json::{Value, json};
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};

async fn db() -> SqlitePool {
    let db = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(":memory:")
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../migrations/0001_core.sql"))
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO projects VALUES('p','project','',''),('q','other','','')")
        .execute(&db)
        .await
        .unwrap();
    init(&db).await.unwrap();
    db
}

async fn add(db: &SqlitePool, id: &str, title: &str, body: &str, project: Option<&str>) -> Value {
    let refs = json!([{"path":"src/lib.rs","symbol":"Type::run","branch":"dev"},{"path":"other","symbol":"alt"}]);
    let memory = json!({"id":id,"title":title,"summary":"","content":body,"kind":"fact","tags":["rust"],"references":refs,
        "project_id":project,"status":"active","revision":1});
    let mut tx = db.begin().await.unwrap();
    sqlx::query(r#"INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",importance,status,revision,created_at,created_by,updated_at,updated_by)
        VALUES(?,?,'',?,'fact',?,'["rust"]',?,'normal','active',1,'','','','')"#)
        .bind(id).bind(title).bind(body).bind(project).bind(refs.to_string()).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO memory_tags VALUES(?,'rust')")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO memory_references(memory_id,ordinal,path,symbol,branch) VALUES(?,0,'src/lib.rs','Type::run','dev'),(?,1,'other','alt',NULL)").bind(id).bind(id).execute(&mut *tx).await.unwrap();
    index(&mut tx, &memory).await.unwrap();
    tx.commit().await.unwrap();
    memory
}

async fn ids(db: &SqlitePool, input: Value) -> Vec<String> {
    search(db, &input).await.unwrap()["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn scope_filters_and_one_hop() {
    let db = db().await;
    add(&db, "shared", "needle", "shared result", None).await;
    add(&db, "a", "neighbor", "connected", Some("p")).await;
    add(&db, "b", "neighbor", "second hop", Some("p")).await;
    add(&db, "c", "needle", "ineligible", Some("q")).await;
    add(&db, "d", "neighbor", "ineligible", Some("q")).await;
    sqlx::query("INSERT INTO relations VALUES('shared','a','references'),('b','a','depends_on'),('d','shared','related_to')").execute(&db).await.unwrap();
    assert_eq!(ids(&db, json!({"query":"needle"})).await, ["shared"]);
    assert_eq!(ids(&db,json!({"query":"needle","project":"p","tag":"rust","kind":"fact","file":"src/lib.rs","symbol":"Type::run","branch":"dev"})).await,["shared","a"]);
    assert!(
        ids(
            &db,
            json!({"query":"needle","all_projects":true,"file":"other","symbol":"Type::run"})
        )
        .await
        .is_empty()
    );
    assert!(
        ids(&db, json!({"query":"needle","tag":"another"}))
            .await
            .is_empty()
    );
    assert_eq!(
        ids(&db, json!({"query":"needle","all_projects":true}))
            .await
            .len(),
        4
    );
    for n in 0..15 {
        let id = format!("x{n}");
        add(&db, &id, "sibling", "text", None).await;
        sqlx::query("INSERT INTO relations VALUES('shared',?,'related_to')")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }
    assert_eq!(
        ids(&db, json!({"query":"needle","limit":40})).await.len(),
        9
    );
}

#[tokio::test]
async fn candidates_have_direct_evidence_without_rendering_or_explanations() -> anyhow::Result<()> {
    let db = db().await;
    add(&db, "shared", "needle", "body", None).await;
    add(&db, "linked", "other", "body", Some("p")).await;
    add(&db, "private", "needle", "body", Some("q")).await;
    sqlx::query("INSERT INTO relations VALUES('shared','linked','related_to')")
        .execute(&db)
        .await?;
    // Decoding either passage would fail.
    sqlx::query("UPDATE memories SET content=CAST(x'ff' AS TEXT)")
        .execute(&db)
        .await?;
    let request = SearchRequest {
        query: "needle".into(),
        project: Some("p".into()),
        ..SearchRequest::default()
    };
    let hits = search_candidates(&db, request.clone()).await?;
    assert_eq!(hits.len(), 2);
    assert_eq!((hits[0].id.as_str(), hits[0].rank), ("shared", 1));
    let signals = &hits[0].signals;
    assert!(signals.bm25.as_ref().unwrap().value < 0.);
    assert_eq!(signals.identifier.as_ref().unwrap().rank, 1);
    assert_eq!(signals.exact_title.as_ref().unwrap().rank, 1);
    assert!(signals.has_direct_match(0.65));
    assert_eq!((hits[1].id.as_str(), hits[1].rank), ("linked", 2));
    assert!(hits[1].signals.graph.is_some());
    assert!(!hits[1].signals.has_direct_match(0.65));
    let limited = search_candidates(
        &db,
        SearchRequest {
            limit: Some(1),
            ..request
        },
    )
    .await?;
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].id, "shared");
    Ok(())
}

#[tokio::test]
async fn typed_search_preserves_json_bytes_and_explanation_budget() -> anyhow::Result<()> {
    let db = db().await;
    add(&db, "a", "title", "水\"\\", Some("p")).await;
    assert!(serde_json::from_value::<SearchRequest>(json!({"unknown":true})).is_err());
    for explain in [false, true] {
        let input = json!({"project":"p","explain":explain});
        let mut item = json!({"id":"a","revision":1,"title":"title","snippet":"水\"\\"});
        if explain {
            let rrf = 1. / 61.;
            item["score"] = json!(rrf * 1.08);
            item["explanation"] = json!({
                "filter":{"rank":1,"rrf":rrf,"value":1.0},
                "importance":"normal","current_project":true,"section":0,"semantic":"off"
            });
        }
        let used = (serde_json::to_vec(&item)?.len() + 2).div_ceil(3);
        let expected = json!({
            "results":[item],"budget":{"estimated":true,"requested":500,"used":used},
            "has_more":false,"truncated":false
        });
        let typed = search_typed(&db, serde_json::from_value(input.clone())?).await?;
        assert_eq!(serde_json::to_vec(&typed)?, serde_json::to_vec(&expected)?);
        assert_eq!(search(&db, &input).await?, expected);
    }
    Ok(())
}

#[tokio::test]
async fn weighted_sections_and_identifier_relevance() {
    let db = db().await;
    add(&db, "a", "cache", "Cache::read\n# Later\nother", None).await;
    add(&db, "b", "other", "cache\n# Details\nCache.read", None).await;
    add(&db, "c", "example", "Cache-read", None).await;
    let weighted = search(&db, &json!({"query":"cache","explain":true}))
        .await
        .unwrap();
    assert_eq!(weighted["results"][0]["id"], "a");
    assert!(
        weighted["results"][0]["explanation"]["bm25"]["value"]
            .as_f64()
            .unwrap()
            < 0.
    );
    add(&db, "d", "Cache::Read", "case", None).await;
    for (q, id) in [
        ("Cache::read", "a"),
        ("Cache.read", "b"),
        ("Cache-read", "c"),
    ] {
        let res = search(&db, &json!({"query":q,"explain":true}))
            .await
            .unwrap();
        let best = &res["results"][0];
        assert_eq!(best["id"], id);
        assert!(best["snippet"].as_str().unwrap().contains(q));
        assert_eq!(best["explanation"]["identifier"]["rank"], 1);
    }
    assert_eq!(ids(&db, json!({"query":"Cache::Read"})).await[0], "d");
    for q in ["AND OR \" NOT", "(\"*):", "unicode 🧑‍💻"] {
        search(&db, &json!({"query":q})).await.unwrap();
    }
}

#[tokio::test]
async fn budget_unicode_and_fallback() {
    let db = db().await;
    add(
        &db,
        "a",
        "🌍",
        &format!("{} needle {}", "水".repeat(300), "🌍".repeat(180)),
        None,
    )
    .await;
    for n in [
        0,
        1,
        2,
        10,
        20,
        50,
        100,
        150,
        200,
        250,
        100_000,
        100_001,
        u64::MAX,
    ] {
        let res = search(
            &db,
            &json!({"query":"needle","budget":n,"semantic":true,"explain":true}),
        )
        .await
        .unwrap();
        assert_eq!(res["budget"]["requested"], n.min(100_000));
        assert!(res["budget"]["used"].as_u64().unwrap() <= n.min(100_000));
        assert_eq!(res["truncated"], true);
        if n >= 200 {
            assert!(
                serde_json::to_vec(&res["results"]).unwrap().len()
                    <= 3 * res["budget"]["used"].as_u64().unwrap() as usize
            );
            assert!(
                res["results"][0]["snippet"]
                    .as_str()
                    .unwrap()
                    .contains("needle")
            );
        }
    }
}

#[tokio::test]
async fn reindex_update_archive_and_remove() {
    let db = db().await;
    let mut m = add(&db, "a", "before", "first", None).await;
    let mut conn = db.acquire().await.unwrap();
    sqlx::query("UPDATE memories SET title='after',revision=2")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(index(&mut conn, &m).await.is_err());
    m["revision"] = json!(2);
    m["title"] = json!("after");
    index(&mut conn, &m).await.unwrap();
    drop(conn);
    assert!(ids(&db, json!({"query":"before"})).await.is_empty());
    reindex(&db).await.unwrap();
    assert_eq!(ids(&db, json!({"query":"after"})).await, ["a"]);
    remove(&mut db.acquire().await.unwrap(), "a").await.unwrap();
    assert!(ids(&db, json!({"query":"after"})).await.is_empty());
    init(&db).await.unwrap();
    assert_eq!(ids(&db, json!({"query":"after"})).await, ["a"]);
    sqlx::query("UPDATE memories SET status='archived'")
        .execute(&db)
        .await
        .unwrap();
    assert!(ids(&db, json!({"query":"after"})).await.is_empty());
}

#[tokio::test]
async fn defaults_and_limits() {
    let db = db().await;
    for n in 0..7 {
        add(&db, &format!("item{n}"), "match", "text", None).await;
    }
    let result = search(&db, &json!({"query":"match"})).await.unwrap();
    assert_eq!(result["budget"]["requested"], 500);
    assert_eq!(result["results"].as_array().unwrap().len(), 5);
    assert_eq!(result["has_more"], true);
    assert!(
        search(
            &db,
            &json!({"query":"match","project":"p","all_projects":true})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn startup_is_scoped_and_skips_graph() {
    let db = db().await;
    for (id, project) in [("a", None), ("b", Some("p")), ("c", Some("q")), ("d", None)] {
        add(&db, id, "same", "words", project).await;
    }
    assert!(ids(&db, json!({"startup":true})).await.is_empty());
    assert_eq!(
        ids(&db, json!({"query":"same","project":"p"})).await[0],
        "b"
    );
    sqlx::query("UPDATE memories SET importance='high' WHERE id!='d'")
        .execute(&db)
        .await
        .unwrap();
    add(&db, "e", "unrelated", "content", None).await;
    sqlx::query("UPDATE memories SET importance='pinned' WHERE id='e'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO relations VALUES('a','e','related_to')")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(ids(&db, json!({"startup":true})).await, ["e", "a"]);
    assert_eq!(
        ids(&db, json!({"startup":true,"query":"same","project":"p"})).await,
        ["b", "a"]
    );
    assert_eq!(
        ids(&db, json!({"file":"src/lib.rs","tag":"rust"}))
            .await
            .len(),
        3
    );
    let result = search(&db, &json!({"query":"same","explain":true,"budget":2000}))
        .await
        .unwrap();
    assert_eq!(
        result["results"][2]["explanation"]["graph"]["seeds"],
        json!(["a"])
    );
}

// Fast scale check of query plans. Uses set-based seeding to isolate retrieval
// time from HTTP, writes and indexing throughput.
#[tokio::test]
#[ignore = "100k memory performance smoke test"]
async fn scale() {
    let db = db().await;
    sqlx::raw_sql(r#"
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<100000)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",importance,status,revision,created_at,created_by,updated_at,updated_by)
        SELECT 'id'||i,'service'||i||' production login','common text','common text','fact',NULL,'[]','[]',
         CASE WHEN i%5000=0 THEN 'high' ELSE 'normal' END,'active',1,'','','','' FROM n;
        INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
        SELECT id,1,0,title,summary,'','src/'||id||'.rs '||id||'::run','' FROM memories;
        INSERT INTO search_identifiers SELECT memory_id||'::run',section_id FROM search_sections;
        INSERT INTO search_identifiers SELECT 'common',section_id FROM search_sections;
        INSERT INTO memory_references(memory_id,ordinal,path) SELECT id,0,'src/'||id||'.rs' FROM memories;
        INSERT INTO memory_tags SELECT id,id FROM memories;
        INSERT INTO search_identifiers SELECT 'production',section_id FROM search_sections;
        INSERT INTO projects VALUES('mid','mid','',''),('wide','wide','',''),
            ('scatter4096','scatter4096','',''),('scatter4097','scatter4097','','');
        UPDATE memories SET project_id=CASE WHEN rowid<=10 THEN 'p'
          WHEN rowid>99487 THEN 'mid' WHEN rowid>97487 THEN 'wide'
          WHEN ((rowid-11)*7919)%97477<4096 THEN 'scatter4096'
          WHEN ((rowid-11)*7919)%97477<8193 THEN 'scatter4097' ELSE 'q' END;
    "#).execute(&db).await.unwrap();
    for n in [4096, 4097] {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM memories WHERE project_id=?")
            .bind(format!("scatter{n}"))
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, n);
    }
    for req in [
        json!({"query":"production","project":"scatter4096"}),
        json!({"query":"production","project":"scatter4097"}),
        json!({"query":"id50000::run","project":"q"}),
        json!({"query":"production","project":"mid"}),
        json!({"query":"production","project":"wide"}),
        json!({"query":"production","project":"p"}),
        json!({"query":"production","file":"src/id99999.rs","all_projects":true}),
        json!({"query":"production","tag":"id99999","all_projects":true}),
        json!({"query":"id99999::run","all_projects":true}),
        json!({"query":"common","all_projects":true}),
        json!({"query":"service99999 production login","all_projects":true}),
        json!({"all_projects":true}),
        json!({"startup":true,"all_projects":true}),
        json!({"file":"src/id99999.rs","all_projects":true}),
        json!({"tag":"id99999","all_projects":true}),
    ] {
        let mut times = Vec::new();
        for _ in 0..20 {
            let start = std::time::Instant::now();
            let response = search(&db, &req).await.unwrap();
            times.push(start.elapsed());
            assert!(!response["results"].as_array().unwrap().is_empty());
        }
        times.sort();
        eprintln!("{req} p50 {:?} p95 {:?}", times[9], times[18]);
    }
}

#[tokio::test]
async fn reindex_invalidates_vectors_and_reschedules_active_sections() {
    let db = db().await;
    sqlx::query("UPDATE embedding_config SET enabled=1")
        .execute(&db)
        .await
        .unwrap();
    add(&db, "x", "Cache", "intro\n# Policy\ncache", None).await;
    let count = || async {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM embedding_jobs),(SELECT count(*) FROM embedding_vectors)",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    assert_eq!(count().await, (3, 0));
    sqlx::raw_sql("INSERT INTO embedding_vectors SELECT section_id,revision,model,generation,zeroblob(1536) FROM embedding_jobs;
        DELETE FROM embedding_jobs;").execute(&db).await.unwrap();
    assert_eq!(count().await, (0, 3));
    reindex(&db).await.unwrap();
    assert_eq!(count().await, (3, 0));
    remove(&mut db.acquire().await.unwrap(), "x").await.unwrap();
    assert_eq!(count().await, (0, 0));
}

#[tokio::test]
async fn late_exact_title_survives_common_posting_limit() {
    let db = db().await;
    sqlx::raw_sql(r#"
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",importance,status,revision,created_at,created_by,updated_at,updated_by)
        SELECT 'id'||i,'old'||i,'','production retry','fact',NULL,'[]','[]','normal','active',1,'','','','' FROM n;
        INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
        SELECT id,1,1,'','','','',content FROM memories;
    "#).execute(&db).await.unwrap();
    add(&db, "latest", "Production retry", "policy", None).await;
    add(&db, "private", "Production retry", "other", Some("q")).await;
    sqlx::query("UPDATE memories SET importance='pinned' WHERE id='latest'")
        .execute(&db)
        .await
        .unwrap();
    let out = search(&db, &json!({"query":"production retry","explain":true}))
        .await
        .unwrap();
    assert_eq!(out["results"][0]["id"], "latest");
    assert_eq!(out["results"][0]["explanation"]["exact_title"]["rank"], 1);
    assert!(
        !ids(&db, json!({"query":"production retry"}))
            .await
            .contains(&"private".to_owned())
    );
}

#[tokio::test]
async fn startup_repairs_only_missing_stale_and_inactive_entries() -> anyhow::Result<()> {
    let db = db().await;
    for id in ["a", "b", "c", "d", "e"] {
        add(&db, id, id, "original", None).await;
    }
    let sections = || {
        sqlx::query_as::<_,(String,i64,i64,i64)>(
        "SELECT memory_id,ordinal,revision,section_id FROM search_sections ORDER BY memory_id,ordinal"
    ).fetch_all(&db)
    };
    let initial = sections().await?;
    // Simulate an existing database receiving the new derived indexes.
    sqlx::raw_sql("DROP INDEX search_active_revision; DROP INDEX search_head_revision;")
        .execute(&db)
        .await?;
    init(&db).await?;
    assert_eq!(sections().await?, initial);

    sqlx::raw_sql(
        "DELETE FROM search_sections WHERE memory_id='a' AND ordinal=0;
        UPDATE memories SET content='replacement',revision=2 WHERE id='c';
        UPDATE memories SET status='archived' WHERE id='d';
        UPDATE memories SET status='superseded' WHERE id='e';",
    )
    .execute(&db)
    .await?;
    init(&db).await?;
    let fixed = sections().await?;
    assert_eq!(fixed.len(), 6);
    for (id, ordinal, revision, section_id) in &fixed {
        assert!(matches!(id.as_str(), "a" | "b" | "c"));
        assert_eq!(*revision, if id == "c" { 2 } else { 1 });
        let previous = initial
            .iter()
            .find(|(m, n, _, _)| m == id && n == ordinal)
            .unwrap();
        assert_eq!(previous.3 == *section_id, id == "b");
    }
    assert_eq!(ids(&db, json!({"query":"replacement"})).await, ["c"]);
    assert_eq!(ids(&db, json!({"query":"original"})).await, ["a", "b"]);
    init(&db).await?;
    assert_eq!(sections().await?, fixed);
    Ok(())
}

#[tokio::test]
async fn excerpts_share_the_budget_and_return_unused_space() {
    let db = db().await;
    let long = "水🌎\n\"\\".repeat(400);
    add(&db, "a", "match", &long, None).await;
    add(&db, "b", "match", &long, None).await;
    add(&db, "c", "match", "short", None).await;
    let large = search(&db, &json!({"query":"match","budget":4000}))
        .await
        .unwrap();
    for hit in large["results"].as_array().unwrap() {
        assert_eq!(
            hit["snippet"],
            if hit["id"] == "c" { "short" } else { &long }
        );
    }
    assert_eq!(large["truncated"], false);
    for budget in [128, 300, 1000] {
        let r = search(&db, &json!({"query":"match","budget":budget}))
            .await
            .unwrap();
        assert_eq!(r["results"].as_array().unwrap().len(), 3);

        let used = r["budget"]["used"].as_u64().unwrap();
        assert!(used <= budget);
        assert!(serde_json::to_vec(&r["results"]).unwrap().len() <= used as usize * 3);
        for hit in r["results"].as_array().unwrap() {
            if hit["id"] == "c" {
                assert_eq!(hit["snippet"], "short");
                continue;
            }
            let text = hit["snippet"].as_str().unwrap();
            assert!(long.starts_with(text) && !text.is_empty());
            if budget == 1000 {
                assert!(text.len() > 640);
            }
        }
    }
}

#[tokio::test]
async fn ranking_before_hydration_skips_discarded_passages_and_tails() {
    let db = db().await;
    for id in ["a", "b", "z"] {
        add(&db, id, "same", "short", None).await;
    }
    // Invalid UTF-8 acts as a tripwire for decoding an unselected passage
    // or a tail past the per-hit allowance. Unfiltered recall ranks z, b, a.
    sqlx::query(
        "UPDATE memories SET content=CASE WHEN id='a' THEN CAST(x'ff' AS TEXT)
        ELSE printf('%0250d',0)||CAST(x'ff' AS TEXT) END",
    )
    .execute(&db)
    .await
    .unwrap();
    let hits = search(&db, &json!({"budget":128,"limit":2})).await.unwrap();
    assert_eq!(hits["results"].as_array().unwrap().len(), 2);
    assert_eq!(hits["results"][0]["id"], "z");
    assert_eq!(hits["results"][1]["id"], "b");
    assert_eq!(hits["truncated"], true);
    assert!(hits["budget"]["used"].as_u64().unwrap() <= 128);
}

#[tokio::test]
async fn reference_metadata_is_scoped_optional_and_charged_at_wire_size() -> anyhow::Result<()> {
    let db = db().await;
    let project = add(&db, "local", "match", "水\"\\", Some("p")).await;
    add(&db, "shared", "match", "shared", None).await;
    add(&db, "remote", "match", "other", Some("q")).await;
    let mut input = json!({"query":"match","project":"p","explain":true,"budget":2000});
    let plain = search(&db, &input).await?;
    input["include_references"] = json!(false);
    assert_eq!(search(&db, &input).await?, plain);
    input["include_references"] = json!(true);
    let response = search(&db, &input).await?;
    let hits = response["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["id"], "local");
    assert_eq!(hits[0]["references"], project["references"]);
    assert_eq!(hits[1]["id"], "shared");
    assert!(hits[1].get("references").is_none());
    let used: usize = hits
        .iter()
        .map(|h| (h.to_string().len() + 2).div_ceil(3))
        .sum();
    assert_eq!(response["budget"]["used"], used);
    assert!(used > plain["budget"]["used"].as_u64().unwrap() as usize);
    for scope in [json!({}), json!({"all_projects":true})] {
        let mut query = scope;
        query["include_references"] = json!(true);
        let result = search(&db, &query).await?;
        assert!(!result["results"].as_array().unwrap().is_empty());
        assert!(
            result["results"]
                .as_array()
                .unwrap()
                .iter()
                .all(|h| h.get("references").is_none())
        );
    }
    Ok(())
}

#[tokio::test]
async fn oversized_references_cannot_displace_hits_or_hide_other_references() -> anyhow::Result<()>
{
    let db = db().await;
    for id in ["a", "b", "z"] {
        add(&db, id, "same", "水🌎", Some("p")).await;
    }
    // A malformed list below the limit is a tripwire for eager hydration.
    let large = json!(vec![json!({"path":"x".repeat(1024)}); 64]);
    sqlx::query(
        r#"UPDATE memories SET "references"=CASE id WHEN 'z' THEN ? ELSE '[{}]' END WHERE id!='b'"#,
    )
    .bind(large.to_string())
    .execute(&db)
    .await?;
    for budget in [64, 128, 500, 100_000] {
        let mut input = json!({"project":"p","limit":2,"budget":budget});
        let plain = search(&db, &input).await?;
        input["include_references"] = json!(true);
        let result = search(&db, &input).await?;
        let hits = result["results"].as_array().unwrap();
        assert_eq!(hits.len(), plain["results"].as_array().unwrap().len());
        assert_eq!(hits[0]["id"], "z");
        assert!(hits.iter().all(|h| h["snippet"] == "水🌎"));
        if budget == 100_000 {
            assert_eq!(hits[0]["references"], large);
        } else {
            assert!(hits[0].get("references").is_none());
        }
        if budget >= 128 {
            assert_eq!(hits[1]["references"].as_array().unwrap().len(), 2);
        }
        let used = result["budget"]["used"].as_u64().unwrap();
        assert!(used <= budget);
        assert!(result["results"].to_string().len() <= used as usize * 3);
    }
    Ok(())
}

#[tokio::test]
async fn metadata_preserves_distant_query_terms_and_the_entire_original_snippet()
-> anyhow::Result<()> {
    for (budget, count) in [(128, 1), (500, 1), (2000, 4)] {
        let db = db().await;
        // Hook relevance can require both terms. Put the second beyond
        // the first few words, but within the original excerpt.
        let body = format!(
            "quartz {}cobalt {}",
            "word ".repeat((budget * 3 / count - 320) / 5),
            "more ".repeat(2000)
        );
        for i in 0..count {
            add(&db, &i.to_string(), "topic", &body, Some("p")).await;
        }
        let mut input =
            json!({"project":"p","query":"quartz cobalt","budget":budget,"explain":true});
        let plain = search(&db, &input).await?;
        assert_eq!(plain["results"].as_array().unwrap().len(), count);
        let snippet = plain["results"][0]["snippet"].as_str().unwrap();
        assert!(
            snippet.contains("quartz") && snippet.contains("cobalt"),
            "{budget}"
        );
        input["include_references"] = json!(true);
        assert_eq!(search(&db, &input).await?, plain);
    }
    Ok(())
}
