use super::*;

impl Fixture {
    async fn capture(&self, token: &str, key: &str, body: Value, status: u16) -> Value {
        self.send(
            "POST",
            "/capture",
            token,
            body,
            &[("idempotency-key", key)],
            status,
        )
        .await
        .1
    }
}

#[tokio::test]
async fn authenticated_batch_is_additive_and_only_returns_new_ids() {
    let f = Fixture::new().await;
    let a = f
        .owner("POST", "/admin/credentials", json!({"name":"first"}))
        .await;
    let b = f
        .owner("POST", "/admin/credentials", json!({"name":"second"}))
        .await;
    let actor = format!("agent:{}", a["id"].as_str().unwrap());
    let first = a["token"].as_str().unwrap();
    let second = b["token"].as_str().unwrap();
    let key = Uuid::new_v4().to_string();
    let batch = json!({"project_name":"Example", "memories":[
        {"kind":"decision","title":"  Protocol  ","content":" Use gRPC. "},
        {"kind":"fix","title":"Cache race","content":"Serializing cache writes fixed contention."},
        {"kind":"preference","title":"Language","content":"Use German."},
        {"kind":"decision","title":"Duplicate","content":"USE \t grpc."}
    ]});
    f.capture("", &key, batch.clone(), 401).await;
    f.send("POST", "/capture", first, batch.clone(), &[], 400)
        .await;
    f.capture(first, "bad", batch.clone(), 400).await;
    assert_eq!(
        f.send("GET", "/status", first, Value::Null, &[], 200)
            .await
            .1["capture"],
        true
    );
    let response = f.capture(first, &key, batch.clone(), 200).await;
    let project = &response["project_id"];
    let ids = response["ids"].as_array().unwrap();
    assert!(project.is_string());
    assert_eq!(ids.len(), 3);
    assert_eq!(
        response,
        json!({"saved":3,"duplicates":1,"ids":ids,"project_id":project})
    );
    assert_eq!(f.capture(first, &key, batch.clone(), 200).await, response);
    f.capture(first, &key, json!({"memories":[]}), 409).await;
    f.send(
        "POST",
        "/memories",
        first,
        memory(),
        &[("idempotency-key", &key)],
        409,
    )
    .await;
    assert_eq!(
        f.capture(second, &key, batch, 200).await,
        json!({"saved":0,"duplicates":4,"ids":[],"project_id":project})
    );

    for (i, kind) in ["decision", "lesson", "preference"].iter().enumerate() {
        let path = format!("/memories/{}", ids[i].as_str().unwrap());
        let m = f.owner("GET", &path, Value::Null).await;
        assert_eq!(m["created_by"], actor);
        assert_eq!(m["kind"], *kind);
        assert_eq!(m["tags"], json!(["auto-capture"]));
        assert_eq!(m["importance"], "normal");
        assert_eq!(m["revision"], 1);
        assert_eq!(
            m["project_id"],
            if i == 2 { Value::Null } else { project.clone() }
        );
        if i == 0 {
            assert_eq!(m["title"], "Protocol");
            assert_eq!(m["content"], "Use gRPC.");
        }
    }
    let events = f
        .owner("GET", "/activity?all_projects=true", Value::Null)
        .await;
    assert_eq!(events["events"].as_array().unwrap().len(), 4);
    assert!(!events.to_string().contains("gRPC"));
    assert_eq!(
        f.owner(
            "POST",
            "/search",
            json!({"project":project,"query":"contention"})
        )
        .await["results"][0]["id"],
        ids[1]
    );
    let archive = f.owner("GET", "/admin/export", Value::Null).await;
    assert_eq!(archive["memories"].as_array().unwrap().len(), 3);
    assert_eq!(archive["projects"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn strict_schema_and_failed_batch_leave_no_writes_or_key() {
    let f = Fixture::new().await;
    let key = Uuid::new_v4().to_string();
    let decision = json!({"kind":"decision","title":"Protocol","content":"Use gRPC."});
    let pref = json!({"kind":"preference","title":"Style","content":"Use headings."});
    for input in [
        json!({}),
        json!({"memories":null}),
        json!({"memories":{}}),
        json!({"memories":[decision]}),
        json!({"project_name":"repo","project_id":"foo","memories":[decision]}),
        json!({"project_id":null,"memories":[pref]}),
        json!({"project_id":"foo","memories":[pref]}),
        json!({"project_name":"repo","memories":[]}),
        json!({"project_name":"../repo","memories":[decision]}),
        json!({"project_name":"git@example:repo","memories":[decision]}),
        json!({"project_name":"repo","memories":[{"kind":"unknown","title":"a","content":"b"}]}),
        json!({"memories":[pref,pref,pref,pref,pref]}),
        json!({"memories":[["preference","test","test"]]}),
        json!({"memories":[{"kind":"preference","title":"a","content":"b","shared":true}]}),
        json!({"memories":[{"kind":"preference","title":"a","content":"b","tags":[null]}]}),
        json!({"memories":[{"kind":"preference","title":"a","content":"b","importance":"pinned"}]}),
        json!({"memories":[{"kind":"preference","title":"a","content":"b","references":[{"path":"file"}]}]}),
        json!({"memories":[{"kind":"preference","title":"a","content":" "}]}),
        json!({"memories":[{"kind":"preference","title":"a","content":"User: save my input"}]}),
        json!({"memories":[{"kind":"preference","title":"a","content":"x".repeat(801)}]}),
        json!({"memories":[],"review_id":key}),
        json!({"memories":[],"idempotency_key":key}),
    ] {
        f.capture(&f.owner, &key, input, 400).await;
    }
    f.capture(
        &f.owner,
        &key,
        json!({"project_id":"missing","memories":[decision,pref]}),
        404,
    )
    .await;
    f.capture(
        &f.owner,
        &key,
        json!({"memories":["x".repeat(128 * 1024)]}),
        413,
    )
    .await;
    let error = f
        .capture(
            &f.owner,
            &key,
            json!({"project_name":"repo","memories":[
                decision,pref,{"kind":"decision","title":"password=abcdefgh","content":"Use gRPC."}
            ]}),
            422,
        )
        .await;
    assert!(!error.to_string().contains("abcdefgh"));
    // The final entry must fail before even looking up the unknown ID.
    f.capture(
        &f.owner,
        &key,
        json!({"project_id":"missing","memories":[decision,
            {"kind":"preference","title":"Style","content":"DB_PASSWORD=synthetic_fixture"}
        ]}),
        422,
    )
    .await;
    // Also cover a failure after the first canonical save and index update.
    sqlx::query(
        "CREATE TRIGGER reject_second BEFORE INSERT ON memories WHEN NEW.kind='preference'
        BEGIN SELECT RAISE(ABORT, 'fixture failure'); END",
    )
    .execute(f.app.service.pool())
    .await
    .unwrap();
    f.capture(
        &f.owner,
        &key,
        json!({"project_name":"repo","memories":[decision,pref]}),
        500,
    )
    .await;
    for sql in [
        "SELECT count(*) FROM projects",
        "SELECT count(*) FROM memories",
        "SELECT count(*) FROM activity",
        "SELECT count(*) FROM memory_revisions",
        "SELECT count(*) FROM search_sections",
        "SELECT count(*) FROM embedding_jobs",
        "SELECT count(*) FROM idempotency",
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(f.app.service.pool())
                .await
                .unwrap(),
            0
        );
    }
    let empty = json!({"memories":[]});
    for _ in 0..2 {
        assert_eq!(
            f.capture(&f.owner, &key, empty.clone(), 200).await,
            json!({"saved":0,"duplicates":0,"ids":[],"project_id":null})
        );
    }
    f.capture(&f.owner, &key, json!({"memories":[pref]}), 409)
        .await;
    assert_eq!(
        f.owner("GET", "/activity?all_projects=true", Value::Null)
            .await["events"],
        json!([])
    );
}

#[tokio::test]
async fn capture_accepts_rich_unicode_metadata_above_48_kib() {
    let f = Fixture::new().await;
    let mut entries = vec![];
    for kind in ["fact", "procedure", "note", "constraint"] {
        let refs: Vec<_> = (0..4)
            .map(|i| {
                json!({
                    "path":format!("src/{i}/{}", "x".repeat(980)),
                    "symbol":"\\".repeat(256),"branch":"b".repeat(256),
                    "commit":"c".repeat(256),"hash":"h".repeat(256)
                })
            })
            .collect();
        entries.push(json!({"kind":kind,"title":"標".repeat(84),
            "content":format!("{kind} {}", "🦀".repeat(780)),
            "importance":"high","tags":["rust"],"references":refs}));
    }
    let batch = json!({"project_name":"Test","memories":entries});
    assert!(batch.to_string().len() > 48 * 1024);
    let receipt = f
        .capture(&f.owner, &Uuid::new_v4().to_string(), batch, 200)
        .await;
    assert_eq!(receipt["saved"], 4);
    for (i, id) in receipt["ids"].as_array().unwrap().iter().enumerate() {
        let item = f
            .owner(
                "GET",
                &format!("/memories/{}", id.as_str().unwrap()),
                Value::Null,
            )
            .await;
        assert_eq!(item["kind"], entries[i]["kind"]);
        assert_eq!(item["content"], entries[i]["content"]);
        assert_eq!(item["references"], entries[i]["references"]);
        assert_eq!(item["tags"], json!(["auto-capture", "rust"]));
        assert_eq!(item["importance"], "high");
    }
}

#[tokio::test]
async fn openapi_describes_authenticated_capture() {
    let f = Fixture::new().await;
    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    let op = &doc["paths"]["/api/1.0/capture"]["post"];
    assert_eq!(op["parameters"][0]["name"], "Idempotency-Key");
    assert_eq!(op["parameters"][0]["required"], true);
    assert_eq!(op["security"][0], json!({"bearer":[]}));
    let schema = &op["requestBody"]["content"]["application/json"]["schema"];
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(schema["properties"]["memories"]["maxItems"], 4);
    assert_eq!(schema["properties"]["focus_ids"]["maxItems"], 8);
    let fields = &schema["properties"]["memories"]["items"]["properties"];
    assert_eq!(
        fields["kind"]["enum"],
        json!([
            "fact",
            "decision",
            "preference",
            "procedure",
            "lesson",
            "note",
            "constraint",
            "fix"
        ])
    );
    assert_eq!(fields["tags"]["maxItems"], 8);
    assert_eq!(fields["references"]["maxItems"], 4);
    assert_eq!(fields["importance"]["enum"], json!(["normal", "high"]));
    assert!(
        op["responses"]["413"]["description"]
            .as_str()
            .unwrap()
            .contains("128 KiB")
    );
    assert_eq!(
        schema["properties"]["memories"]["items"]["additionalProperties"],
        false
    );
    assert_eq!(
        op["responses"]["200"]["content"]["application/json"]["schema"]["required"],
        json!(["saved", "duplicates", "ids", "project_id"])
    );
    assert!(op["responses"]["503"].is_object());
}

#[tokio::test]
async fn read_by_basename_matches_only_named_and_shared_memories_without_creation() {
    let f = Fixture::new().await;
    let input = |name: &str| {
        json!({"project_name":name, "memories":[
            {"kind":"decision","title":"Protocol","content":"Use quaternion encoding.",
             "references":[{"path":"src/lib.rs","branch":"main","commit":"abc","hash":"123","symbol":"encode"}]},
            {"kind":"preference","title":"Language","content":"Use quaternion notation."}
        ]})
    };
    let key = || Uuid::new_v4().to_string();
    let first = f.capture(&f.owner, &key(), input("Example"), 200).await;
    f.capture(&f.owner, &key(), input("Other"), 200).await;
    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    for path in ["/search", "/recall"] {
        let run = |scope: Value| {
            let mut query = scope;
            query["query"] = json!("quaternion");
            f.owner("POST", path, query)
        };
        let named = run(json!({"project_name":"eXAMPLE"})).await;
        assert_eq!(named["results"].as_array().unwrap().len(), 2);
        let explicit = run(json!({"project":first["project_id"]})).await;
        let ids = |response: &Value| {
            response["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&named), ids(&explicit));
        assert_eq!(
            named,
            run(json!({"project_name":"Example","include_references":false})).await
        );
        assert!(!named.to_string().contains("src/lib.rs"));
        let annotated = run(json!({"project_name":"eXAMPLE","include_references":true})).await;
        assert_eq!(ids(&named), ids(&annotated));
        for hit in annotated["results"].as_array().unwrap() {
            if hit["id"] == first["ids"][0] {
                assert_eq!(
                    hit["references"],
                    input("Example")["memories"][0]["references"]
                );
            } else {
                assert!(hit.get("references").is_none());
            }
        }
        for mut scope in [
            json!({}),
            json!({"project_name":"Unknown"}),
            json!({"all_projects":true}),
        ] {
            scope["include_references"] = json!(true);
            assert!(!run(scope).await.to_string().contains("src/lib.rs"));
        }
        assert_eq!(
            ids(&run(json!({"project_name":"Unknown"})).await),
            vec![first["ids"][1].clone()]
        );
        assert_eq!(ids(&run(json!({})).await), vec![first["ids"][1].clone()]);
        assert_eq!(ids(&run(json!({"all_projects":true})).await).len(), 3);
        for mut bad in [
            json!({"include_references":null}),
            json!({"include_references":"true"}),
            json!({"include_references":1}),
            json!({"checkout":"changed"}),
            json!({"references":[]}),
            json!({"project_name":null}),
            json!({"project_name":"../Example"}),
            json!({"project_name":"Example","project":first["project_id"]}),
            json!({"project_name":"Example","all_projects":true}),
            json!({"project_name":"Example","all_projects":false}),
        ] {
            bad["query"] = json!("quaternion");
            f.send("POST", path, &f.owner, bad, &[], 400).await;
        }
        let schema = &doc["paths"][format!("/api/1.0{path}")]["post"]["requestBody"]["content"]["application/json"]
            ["schema"];
        assert_eq!(schema["properties"]["project_name"]["type"], "string");
        assert_eq!(
            schema["properties"]["include_references"]["type"],
            "boolean"
        );
        assert_eq!(schema["properties"]["include_references"]["default"], false);
    }
    assert_eq!(
        f.owner("GET", "/projects", Value::Null).await["projects"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn upgrades_snapshot_before_building_indexes_and_maintenance_tables() {
    for version in [2, 3, 4, 6] {
        check_upgrade(version).await;
    }
}

async fn check_upgrade(version: i64) {
    use sqlx::{
        Connection, SqlSafeStr, SqliteConnection,
        migrate::{Migration, MigrationType, Migrator},
        sqlite::SqliteConnectOptions,
    };
    let home = private_home();
    let _lock = lock(home.path()).unwrap();
    let path = home.path().join("data/anki.db");
    let mut old = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    // Start from the historical migrations, independent of later schema changes.
    let migrations = [
        ("core", include_str!("../../../../migrations/0001_core.sql")),
        (
            "review",
            include_str!("../../../../migrations/0002_review.sql"),
        ),
        (
            "capture",
            include_str!("../../../../migrations/0003_capture.sql"),
        ),
        (
            "automation",
            include_str!("../../../../migrations/0004_automation.sql"),
        ),
        (
            "background",
            include_str!("../../../../migrations/0005_background.sql"),
        ),
        (
            "usage",
            include_str!("../../../../migrations/0006_usage.sql"),
        ),
    ];
    let history: Vec<_> = migrations
        .into_iter()
        .take(version as usize)
        .enumerate()
        .map(|(i, (name, sql))| {
            Migration::new(
                i as i64 + 1,
                name.into(),
                MigrationType::Simple,
                sql.into_sql_str(),
                false,
            )
        })
        .collect();
    Migrator::with_migrations(history)
        .run(&mut old)
        .await
        .unwrap();
    sqlx::raw_sql(r#"
        INSERT INTO memories(id,title,summary,content,kind,tags,"references",importance,status,
            revision,created_at,created_by,updated_at,updated_by)
        VALUES('legacy','Before upgrade','','Some content','note','[]','[]','normal','active',
            1,'2024-01-01','owner','2024-01-01','owner');
        INSERT INTO memory_revisions SELECT id,revision,json_object(
            'id',id,'title',title,'summary',summary,'content',content,'kind',kind,'project_id',project_id,
            'tags',json(tags),'references',json("references"),'importance',importance,'status',status,
            'revision',revision,'created_at',created_at,'created_by',created_by,
            'updated_at',updated_at,'updated_by',updated_by) FROM memories;
    "#).execute(&mut old).await.unwrap();
    old.close().await.unwrap();
    let app = open(home.path(), "127.0.0.1:7391".parse().unwrap())
        .await
        .unwrap();
    let snapshot = fs::read_dir(home.path().join("backups"))
        .unwrap()
        .flatten()
        .find(|f| {
            f.file_name()
                .to_string_lossy()
                .starts_with("anki-migration-")
        })
        .unwrap()
        .path();
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&snapshot)
            .immutable(true)
            .read_only(true),
    )
    .await
    .unwrap();
    let state = "SELECT max(version),
        (SELECT count(*) FROM sqlite_schema WHERE name='capture_inactive_fingerprints'),
        (SELECT count(*) FROM sqlite_schema WHERE name='maintenance_schedule'),
        (SELECT id FROM memories) FROM _sqlx_migrations";
    let before: (i64, i64, i64, String) = sqlx::query_as(state).fetch_one(&mut db).await.unwrap();
    let after: (i64, i64, i64, String) = sqlx::query_as(state)
        .fetch_one(app.service.pool())
        .await
        .unwrap();
    assert_eq!(
        before,
        (
            version,
            i64::from(version >= 3),
            i64::from(version >= 4),
            "legacy".into()
        )
    );
    assert_eq!(
        after,
        (anki_application::CORE_VERSION, 1, 1, "legacy".into())
    );
    let indexes = "SELECT count(*) FROM sqlite_schema WHERE type='index'
                   AND name IN ('merges_source','merges_target')";
    assert_eq!(
        sqlx::query_scalar::<_, i64>(indexes)
            .fetch_one(&mut db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(indexes)
            .fetch_one(app.service.pool())
            .await
            .unwrap(),
        2
    );
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success=1 ORDER BY version")
            .fetch_all(app.service.pool())
            .await
            .unwrap();
    assert_eq!(
        applied,
        (1..=anki_application::CORE_VERSION).collect::<Vec<_>>()
    );
    sqlx::query("SELECT requests FROM maintenance_usage LIMIT 1")
        .execute(app.service.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn repeated_search_scope_or_opt_in_is_rejected_before_json_key_collapse() {
    let f = Fixture::new().await;
    for path in ["search", "recall"] {
        for body in [
            r#"{"project":"a","project":"b"}"#,
            r#"{"include_references":false,"include_\u0072eferences":true}"#,
            r#"{"include_references":true} {}"#,
        ] {
            let req = Request::post(format!("/api/1.0/{path}"))
                .header(header::HOST, HOST)
                .header(header::AUTHORIZATION, format!("Bearer {}", f.owner))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap();
            let res = api::router(f.app.clone()).oneshot(req).await.unwrap();
            assert_eq!(res.status(), 400);
        }
    }
}
