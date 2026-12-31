use super::*;
use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, header},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

const HOST: &str = "localhost:5173";
const ORIGIN: &str = "http://localhost:5173";

fn private_home() -> TempDir {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir().unwrap()
}

struct Fixture {
    app: App,
    owner: String,
    home: TempDir,
}
impl Fixture {
    async fn new() -> Self {
        let home = private_home();
        let lock = lock(home.path()).unwrap();
        let app = open(home.path(), "127.0.0.1:7391".parse().unwrap())
            .await
            .unwrap();
        let owner = fs::read_to_string(home.path().join("owner.token"))
            .unwrap()
            .trim()
            .to_owned();
        drop(lock);
        Self { app, home, owner }
    }
    async fn send(
        &self,
        method: &str,
        path: &str,
        token: &str,
        input: Value,
        headers: &[(&str, &str)],
        expected: u16,
    ) -> (HeaderMap, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("/api/1.0{path}"));
        if !headers.iter().any(|(k, _)| *k == "host") {
            req = req.header(header::HOST, HOST);
        }
        if !token.is_empty() {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        for &(name, v) in headers {
            req = req.header(name, v);
        }
        let body = if input.is_null() {
            Body::empty()
        } else {
            req = req.header(header::CONTENT_TYPE, "application/json");
            Body::from(input.to_string())
        };
        let res = api::router(self.app.clone())
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let (parts, body) = res.into_parts();
        assert!(parts.headers.contains_key("x-request-id"));
        let bytes = to_bytes(body, usize::MAX).await.unwrap();
        let output = serde_json::from_slice::<Value>(&bytes)
            .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
        assert_eq!(parts.status.as_u16(), expected, "{method} {path}: {output}");
        if expected >= 400 {
            assert!(output["error"]["code"].is_string() && output["error"]["message"].is_string());
        }
        (parts.headers, output)
    }
    async fn owner(&self, method: &str, path: &str, body: Value) -> Value {
        self.send(method, path, &self.owner, body, &[], 200).await.1
    }
    async fn backup(&self) -> PathBuf {
        let result = self
            .owner("POST", "/admin/backup", json!({"action":"create"}))
            .await;
        PathBuf::from(result["path"].as_str().unwrap())
    }
}
fn memory() -> Value {
    json!({"title":"Sample","content":"Orange fox","project_id":null})
}

#[tokio::test]
async fn credentials_are_private_revocable_and_attributed() {
    let f = Fixture::new().await;
    f.send("GET", "/status", "", Value::Null, &[], 401).await;
    let cred = f
        .owner("POST", "/admin/credentials", json!({"name":"tester"}))
        .await;
    let id = cred["id"].as_str().unwrap();
    let token = cred["token"].as_str().unwrap();
    let list = f.owner("GET", "/admin/credentials", Value::Null).await;
    assert!(!list.to_string().contains(token));
    let hash: Vec<u8> = sqlx::query_scalar("SELECT digest FROM server_credentials")
        .fetch_one(f.app.service.pool())
        .await
        .unwrap();
    assert_eq!(hash.len(), 32);
    let key = Uuid::new_v4().to_string();
    let (_, created) = f
        .send(
            "POST",
            "/memories",
            token,
            memory(),
            &[("idempotency-key", &key)],
            200,
        )
        .await;
    assert_eq!(created["created_by"], format!("agent:{id}"));
    for (verb, path) in [
        ("GET", "/admin/export"),
        ("GET", "/metrics"),
        ("POST", "/admin/reindex"),
        ("POST", "/memories/some/purge"),
        ("DELETE", "/memories/some"),
    ] {
        f.send(verb, path, token, Value::Null, &[], 403).await;
    }
    f.owner("DELETE", &format!("/admin/credentials/{id}"), Value::Null)
        .await;
    f.send("GET", "/status", token, Value::Null, &[], 401).await;
}

#[tokio::test]
async fn sessions_require_same_origin_and_logout_invalidates() {
    let f = Fixture::new().await;
    let body = json!({"token":f.owner});
    f.send("POST", "/session", "", body.clone(), &[], 403).await;
    f.send(
        "POST",
        "/session",
        "",
        body.clone(),
        &[("host", "evil.test"), ("origin", "http://evil.test")],
        403,
    )
    .await;
    let (headers, _) = f
        .send("POST", "/session", "", body, &[("origin", ORIGIN)], 200)
        .await;
    let set = headers[header::SET_COOKIE].to_str().unwrap();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict") && !set.contains(&f.owner));
    let cookie = set.split(';').next().unwrap();
    f.send(
        "GET",
        "/status",
        "",
        Value::Null,
        &[("cookie", cookie)],
        200,
    )
    .await;
    for origin in ["null", "http://evil.test", "http://localhost:9000"] {
        f.send(
            "POST",
            "/projects",
            "",
            json!({"name":"test"}),
            &[("cookie", cookie), ("origin", origin)],
            403,
        )
        .await;
    }
    f.send(
        "POST",
        "/projects",
        "",
        json!({"name":"test"}),
        &[("cookie", cookie)],
        403,
    )
    .await;
    f.send(
        "DELETE",
        "/session",
        "",
        Value::Null,
        &[("origin", ORIGIN), ("cookie", cookie)],
        200,
    )
    .await;
    f.send(
        "GET",
        "/status",
        "",
        Value::Null,
        &[("cookie", cookie)],
        401,
    )
    .await;
}

#[tokio::test]
async fn optimistic_mutations_and_retries() {
    let f = Fixture::new().await;
    let id = Uuid::new_v4().to_string();
    let key = [("idempotency-key", id.as_str())];
    f.send("POST", "/memories", &f.owner, memory(), &[], 400)
        .await;
    f.send(
        "POST",
        "/memories",
        &f.owner,
        json!({"actor":"owner"}),
        &key,
        400,
    )
    .await;
    f.send(
        "POST",
        "/maintenance/merge",
        &f.owner,
        json!({"source_revision":1}),
        &key,
        400,
    )
    .await;
    let (headers, created) = f
        .send("POST", "/memories", &f.owner, memory(), &key, 200)
        .await;
    assert_eq!(headers[header::ETAG], "\"1\"");
    assert_eq!(
        created,
        f.send("POST", "/memories", &f.owner, memory(), &key, 200)
            .await
            .1
    );
    let path = format!("/memories/{}", created["id"].as_str().unwrap());
    f.send("PATCH", &path, &f.owner, json!({"content":"new"}), &[], 428)
        .await;
    f.send(
        "PATCH",
        &path,
        &f.owner,
        json!({"content":"new"}),
        &[("if-match", "1")],
        400,
    )
    .await;
    for status in [200, 412] {
        f.send(
            "PATCH",
            &path,
            &f.owner,
            json!({"content":"new"}),
            &[("if-match", "\"1\"")],
            status,
        )
        .await;
    }
    let history = f
        .owner("GET", &format!("{path}/revisions"), Value::Null)
        .await;
    assert_eq!(history["revisions"].as_array().unwrap().len(), 2);
    let docs = f
        .send("GET", "/openapi.json", "", Value::Null, &[], 200)
        .await
        .1;
    assert_eq!(docs["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(docs["paths"]["/api/1.0/memories"]["post"].is_object());
    let stats = f.owner("GET", "/metrics", Value::Null).await;
    assert!(stats.as_str().unwrap().contains("anki_indexed_memories 1"));
    f.send("GET", "/unknown", "", Value::Null, &[], 404).await;
}

#[tokio::test]
async fn import_validates_before_atomic_publish() {
    let from = Fixture::new().await;
    let to = Fixture::new().await;
    let token = Uuid::new_v4().to_string();
    from.send(
        "POST",
        "/memories",
        &from.owner,
        memory(),
        &[("idempotency-key", &token)],
        200,
    )
    .await;
    let data = from.owner("GET", "/admin/export", Value::Null).await;
    let mut invalid = data.clone();
    invalid["memories"]
        .as_array_mut()
        .unwrap()
        .push(json!({"title":"missing content"}));
    to.send("POST", "/admin/import", &to.owner, invalid, &[], 400)
        .await;
    assert_eq!(
        to.owner("GET", "/memories", Value::Null).await["memories"],
        json!([])
    );
    let imported = to.owner("POST", "/admin/import", data).await;
    assert_eq!(imported["imported"], 1);
    let results = to.owner("POST", "/search", json!({"query":"Orange"})).await;
    assert_eq!(results["results"][0]["title"], "Sample");
}

#[tokio::test]
async fn restore_is_locked_verified_and_preserves_a_rollback_snapshot() {
    let f = Fixture::new().await;
    let home = f.home.path();
    let token = f
        .owner("POST", "/admin/credentials", json!({"name":"old"}))
        .await;
    let path = f.backup().await;
    f.owner(
        "POST",
        "/admin/backup",
        json!({"action":"verify","path":path}),
    )
    .await;
    f.owner("POST", "/projects", json!({"name":"later"})).await;
    sqlx::query("INSERT INTO maintenance_usage(day,requests) VALUES(date('now'),7)")
        .execute(f.app.service.pool())
        .await
        .unwrap();
    f.app.service.pool().close().await;
    let guard = lock(home).unwrap();
    assert!(restore(home, &path).await.is_err());
    drop(guard);
    let corrupt = home.join("broken.db");
    fs::write(&corrupt, b"invalid").unwrap();
    assert!(restore(home, &corrupt).await.is_err());
    restore(home, &path).await.unwrap();
    let restored = open(home, "127.0.0.1:7391".parse().unwrap()).await.unwrap();
    assert_eq!(
        restored
            .service
            .maintenance_control("status")
            .await
            .unwrap()["paused"],
        true
    );
    assert_eq!(
        crate::maintenance::status(&restored).await.unwrap()["requests_today"],
        7
    );
    let projects = restored
        .service
        .execute("owner", "projects.list", json!({}))
        .await
        .unwrap();
    assert_eq!(projects["projects"], json!([]));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", token["token"].as_str().unwrap())
            .parse()
            .unwrap(),
    );
    assert!(
        restored
            .auth
            .authenticate(restored.service.pool(), &headers, false)
            .await
            .is_err()
    );
    restored.service.pool().close().await;
    let rollback = fs::read_dir(home.join("backups"))
        .unwrap()
        .flatten()
        .find(|f| f.file_name().to_string_lossy().contains("before-restore"))
        .unwrap();
    restore(home, &rollback.path()).await.unwrap();
    let recovered = open(home, "127.0.0.1:7391".parse().unwrap()).await.unwrap();
    assert_eq!(
        recovered
            .service
            .execute("owner", "projects.list", json!({}))
            .await
            .unwrap()["projects"][0]["name"],
        "later"
    );
}

#[tokio::test]
async fn blocked_checkpoint_preserves_committed_wal() {
    let f = Fixture::new().await;
    let path = f.backup().await;
    let mut reader = f.app.service.pool().begin().await.unwrap();
    sqlx::query("SELECT * FROM projects")
        .fetch_all(&mut *reader)
        .await
        .unwrap();
    f.owner("POST", "/projects", json!({"name":"committed"}))
        .await;
    let error = restore(f.home.path(), &path).await.unwrap_err();
    assert!(error.to_string().contains("checkpoint"), "{error:#}");
    reader.rollback().await.unwrap();
    assert_eq!(
        f.owner("GET", "/projects", Value::Null).await["projects"][0]["name"],
        "committed"
    );
}

#[tokio::test]
async fn repeated_init_preserves_private_credentials() {
    let home = private_home();
    init(home.path()).await.unwrap();
    let token = owner_token(home.path()).unwrap();
    init(home.path()).await.unwrap();
    assert_eq!(token, owner_token(home.path()).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in ["owner.token", "server.lock", "data/anki.db"] {
            assert_eq!(
                fs::metadata(home.path().join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}

impl Fixture {
    async fn create(&self, title: &str, importance: &str) -> String {
        let body = json!({"title":title,"content":"shared content","project_id":null,"importance":importance});
        let key = Uuid::new_v4().to_string();
        let data = self
            .send(
                "POST",
                "/memories",
                &self.owner,
                body,
                &[("idempotency-key", &key)],
                200,
            )
            .await
            .1;
        data["id"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn startup_recall_returns_only_prioritized_memories() {
    let f = Fixture::new().await;
    f.create("Ordinary", "normal").await;
    let pinned = f.create("Critical", "pinned").await;
    let response = f
        .owner(
            "POST",
            "/recall",
            json!({"startup":true,"query":"","budget":800,"explain":true}),
        )
        .await;
    assert_eq!(response["results"].as_array().unwrap().len(), 1);
    assert_eq!(response["results"][0]["id"], pinned);
    assert_eq!(response["maintenance"], false);
    assert_eq!(response["capture"], true);
    assert_eq!(response["background_maintenance"], true);
    let search = f.owner("POST", "/search", json!({"query":"shared"})).await;
    assert!(search.get("maintenance").is_none());
    assert!(response["budget"]["used"].as_u64().unwrap() > 0);
    let docs = f
        .send("GET", "/openapi.json", "", Value::Null, &[], 200)
        .await
        .1;
    for path in ["/api/1.0/search", "/api/1.0/recall"] {
        assert_eq!(
            docs["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]
                ["budget"]["maximum"],
            100_000
        );
        assert_eq!(
            docs["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]
                ["startup"]["type"],
            "boolean"
        );
    }
}

#[tokio::test]
async fn merged_sources_stay_out_of_recall_after_portable_import() {
    let f = Fixture::new().await;
    let dest = Fixture::new().await;
    let source = f.create("Old", "pinned").await;
    let target = f.create("Current", "pinned").await;
    let apply = f.preview(&source, &target).await;
    f.merge(apply, 200).await;
    let export = f.owner("GET", "/admin/export", Value::Null).await;
    dest.owner("POST", "/admin/import", export).await;
    let response = dest
        .owner("POST", "/recall", json!({"query":"shared"}))
        .await;
    assert_eq!(response["results"].as_array().unwrap().len(), 1);
    assert_eq!(response["results"][0]["title"], "Current");
    assert_eq!(
        dest.owner("GET", "/memories?status=archived", Value::Null)
            .await["memories"][0]["title"],
        "Old"
    );
}

#[tokio::test]
async fn incompatible_snapshots_leave_live_database_unchanged() {
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
    let f = Fixture::new().await;
    f.create("Original", "normal").await;
    let missing = f.backup().await;
    let mismatch = f.backup().await;
    f.create("Later", "normal").await;
    f.app.service.pool().close().await;
    for (path, sql) in [
        (
            missing,
            "DROP TRIGGER revision_retained; DELETE FROM memory_revisions",
        ),
        (
            mismatch,
            "UPDATE _sqlx_migrations SET checksum=zeroblob(48)",
        ),
    ] {
        let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
            .await
            .unwrap();
        sqlx::raw_sql(sql).execute(&mut db).await.unwrap();
        db.close().await.unwrap();
        let live = f.home.path().join("data/anki.db");
        let before = fs::read(&live).unwrap();
        assert!(restore(f.home.path(), &path).await.is_err());
        assert_eq!(before, fs::read(&live).unwrap());
    }
}

#[tokio::test]
async fn supersession_requires_both_revisions_and_replays_current_versions() {
    let f = Fixture::new().await;
    let a = f.create("First", "normal").await;
    let b = f.create("Second", "normal").await;
    let c = f.create("Third", "normal").await;
    let mut edge = json!({"source":a,"target":b,"relation":"supersedes"});
    for method in ["POST", "DELETE"] {
        f.send(method, "/relations", &f.owner, edge.clone(), &[], 400)
            .await;
    }
    edge["source_revision"] = json!(1);
    edge["target_revision"] = json!(1);
    f.owner("POST", "/relations", edge.clone()).await;
    f.owner("POST","/relations",json!({"source":b,"target":c,"relation":"supersedes","source_revision":2,"target_revision":1})).await;
    let dest = Fixture::new().await;
    let archive = f.owner("GET", "/admin/export", Value::Null).await;
    dest.owner("POST", "/admin/import", archive).await;
    let list = dest
        .owner("GET", "/memories?status=superseded", Value::Null)
        .await;
    assert_eq!(list["memories"].as_array().unwrap().len(), 2);
    f.send("DELETE", "/relations", &f.owner, edge.clone(), &[], 412)
        .await;
    edge["target_revision"] = json!(2);
    f.owner("DELETE", "/relations", edge).await;
}

#[tokio::test]
async fn stale_journal_blocks_restore_into_an_empty_home() {
    let f = Fixture::new().await;
    let path = f.backup().await;
    let dest = private_home();
    let data = dest.path().join("data");
    private_dir(&data).unwrap();
    let journal = data.join("anki.db-wal");
    fs::write(&journal, b"orphaned journal").unwrap();
    assert!(restore(dest.path(), &path).await.is_err());
    assert_eq!(fs::read(journal).unwrap(), b"orphaned journal");
    assert!(!data.join("anki.db").exists());
}

#[tokio::test]
async fn scheduled_snapshots_keep_weekly_recovery_points() {
    use std::time::{Duration, SystemTime};
    let f = Fixture::new().await;
    let manual = f.backup().await;
    let dir = f.home.path().join("backups");
    let old = SystemTime::now() - Duration::from_secs(40 * 86400);
    for _ in 0..2 {
        let path = dir.join(format!("anki-auto-123-{}.db", Uuid::new_v4()));
        fs::copy(&manual, &path).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    backup::automatic(&f.app).await.unwrap();
    backup::automatic(&f.app).await.unwrap();
    // One recent, one weekly, one untouched manual snapshot.
    assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
    assert!(manual.exists());
}

#[tokio::test]
async fn ui_and_operational_routes_have_separate_fallbacks() {
    let f = Fixture::new().await;
    let router = api::router(f.app.clone());
    let root_status = if cfg!(web_assets) { 200 } else { 503 };
    let page_status = if cfg!(web_assets) { 200 } else { 404 };
    for (path, status) in [
        ("/", root_status),
        ("/graph", page_status),
        ("/memories?project=team%2Fpayments", page_status),
        ("/review?project=all", page_status),
        ("/activity", page_status),
        ("/archive", page_status),
        ("/retrieval", page_status),
        ("/settings", page_status),
        ("/unknown?project=all", page_status),
        ("/ready", 200),
        ("/health", 200),
        ("/metrics", 401),
        ("/api/unknown", 404),
        ("/assets/missing.js", 404),
        ("/../owner.token", 404),
    ] {
        let request = Request::builder()
            .uri(path)
            .header("host", HOST)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{path}");
        if status == 200 && !matches!(path, "/ready" | "/health") {
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "text/html",
                "{path}"
            );
        }
    }
}

impl Fixture {
    async fn restart(&mut self) {
        self.app.service.pool().close().await;
        let _lock = lock(self.home.path()).unwrap();
        self.app = open(self.home.path(), "127.0.0.1:7391".parse().unwrap())
            .await
            .unwrap();
    }
    async fn overview(&self) -> Value {
        self.owner("GET", "/admin/overview", Value::Null).await
    }
}

#[tokio::test]
async fn admin_settings_are_owner_only_and_strictly_validated() {
    let f = Fixture::new().await;
    let cred = f
        .owner("POST", "/admin/credentials", json!({"name":"tester"}))
        .await;
    for (method, path, input) in [
        ("GET", "/admin/overview", Value::Null),
        ("PUT", "/admin/settings", json!({"backup_enabled":false})),
    ] {
        f.send(method, path, "", input.clone(), &[], 401).await;
        f.send(
            method,
            path,
            cred["token"].as_str().unwrap(),
            input,
            &[],
            403,
        )
        .await;
    }
    let defaults = f.overview().await;
    assert_eq!(defaults["retention_weeks"], 12);
    assert_eq!(defaults["retention_days"], 30);
    assert_eq!(defaults["default_limit"], 5);
    assert_eq!(defaults["default_token_budget"], 500);
    for input in [
        json!({}),
        json!({"unknown":1}),
        json!({"backup_enabled":0}),
        json!({"interval_hours":0}),
        json!({"retention_days":-1}),
        json!({"retention_weeks":5201}),
        json!({"default_token_budget":0}),
        json!({"default_limit":101,"backup_enabled":false}),
        json!({"default_limit":"20"}),
        json!({"default_limit":null}),
        json!({"default_limit":1.5}),
    ] {
        f.send("PUT", "/admin/settings", &f.owner, input, &[], 400)
            .await;
    }
    assert_eq!(f.overview().await["backup_enabled"], true);
    assert!(!f.home.path().join("server-settings.json").exists());
    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    assert!(doc["paths"]["/api/1.0/admin/overview"]["get"].is_object());
    assert!(doc["paths"]["/api/1.0/admin/settings"]["put"].is_object());
    let schema = &doc["components"]["schemas"]["SettingsPatch"];
    assert_eq!(schema["properties"]["default_limit"]["maximum"], 100);
    assert!(schema.get("required").is_none());
    assert_eq!(schema["additionalProperties"], false);
}

#[tokio::test]
async fn sparse_settings_override_toml_and_survive_restart() {
    let mut f = Fixture::new().await;
    let config = f.home.path().join("config.toml");
    let first = "[search]\ndefault_token_budget=650\ndefault_limit=2\n[backup]\ninterval_hours=8\n";
    fs::write(&config, first).unwrap();
    f.restart().await;
    assert_eq!(f.overview().await["interval_hours"], 8);
    f.create("First", "normal").await;
    f.create("Second", "normal").await;
    let result = f.owner("POST", "/search", json!({"query":"shared"})).await;
    assert_eq!(result["budget"]["requested"], 650);
    assert_eq!(result["results"].as_array().unwrap().len(), 2);
    f.owner(
        "PUT",
        "/admin/settings",
        json!({"backup_enabled":false,"default_limit":1}),
    )
    .await;
    let update = f
        .owner("PUT", "/admin/settings", json!({"interval_hours":3}))
        .await;
    assert_eq!(update["backup_enabled"], false);
    assert_eq!(update["interval_hours"], 3);
    assert_eq!(update["default_token_budget"], 650);
    assert_eq!(fs::read_to_string(&config).unwrap(), first);
    let response = f.owner("POST", "/recall", json!({"query":"shared"})).await;
    assert_eq!(response["results"].as_array().unwrap().len(), 1);
    let explicit = f
        .owner(
            "POST",
            "/search",
            json!({"query":"shared","limit":2,"budget":700}),
        )
        .await;
    assert_eq!(explicit["budget"]["requested"], 700);
    assert_eq!(explicit["results"].as_array().unwrap().len(), 2);
    let second = "[search]\ndefault_token_budget=750\ndefault_limit=4\n[backup]\ninterval_hours=4\nretention_days=21\n";
    fs::write(&config, second).unwrap();
    f.restart().await;
    let stats = f.overview().await;
    assert_eq!(stats["backup_enabled"], false);
    assert_eq!(stats["interval_hours"], 3);
    assert_eq!(stats["retention_days"], 21);
    assert_eq!(stats["default_token_budget"], 750);
    assert_eq!(stats["default_limit"], 1);
    assert_eq!(stats["search_count"], 0);
    assert_eq!(stats["mutations"], 2);
    assert_eq!(fs::read_to_string(config).unwrap(), second);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = fs::metadata(f.home.path().join("server-settings.json")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }
}

#[tokio::test]
async fn overview_and_metrics_measure_all_projects_and_successful_requests() {
    let mut f = Fixture::new().await;
    let archive = f.create("Archived", "normal").await;
    f.send(
        "POST",
        &format!("/memories/{archive}/archive"),
        &f.owner,
        json!({}),
        &[("if-match", "\"1\"")],
        200,
    )
    .await;
    let project = f.owner("POST", "/projects", json!({"name":"Other"})).await;
    let mut scoped = memory();
    scoped["project_id"] = project["id"].clone();
    f.send(
        "POST",
        "/memories",
        &f.owner,
        scoped,
        &[("idempotency-key", &Uuid::new_v4().to_string())],
        200,
    )
    .await;
    let newer = f.create("Current", "normal").await;
    let older = f.create("Replaced", "normal").await;
    f.owner("POST","/relations",json!({"source":newer,"target":older,"relation":"supersedes","source_revision":1,"target_revision":1})).await;
    f.owner("POST", "/search", json!({"query":"absentneedle"}))
        .await;
    let hit = f.owner("POST", "/recall", json!({"query":"shared"})).await;
    f.backup().await;
    let stats = f.overview().await;
    assert_eq!(stats["active"], 2);
    assert_eq!(stats["archived"], 1);
    assert_eq!(stats["superseded"], 1);
    assert_eq!(stats["search_count"], 2);
    assert_eq!(stats["empty_searches"], 1);
    assert_eq!(stats["recall_tokens"], hit["budget"]["used"]);
    assert_eq!(stats["pending_jobs"], 0);
    for field in [
        "sections",
        "mutations",
        "database_bytes",
        "wal_bytes",
        "backup_last_success",
    ] {
        assert!(stats[field].as_u64().unwrap() > 0, "{field}: {stats}");
    }
    let metrics = f.owner("GET", "/metrics", Value::Null).await;
    let text = metrics.as_str().unwrap();
    for metric in [
        "anki_db_write_duration_seconds_count 7",
        "anki_search_duration_seconds_count 2",
        "anki_empty_searches_total 1",
        "anki_index_pending_jobs 0",
        "anki_wal_bytes ",
    ] {
        assert!(text.contains(metric), "{text}");
    }
    f.restart().await;
    let restarted = f.overview().await;
    assert!(restarted["backup_last_success"].as_u64().unwrap() > 0);
    assert_eq!(restarted["empty_searches"], 0);
}

#[tokio::test]
async fn scheduler_responds_to_live_preference_changes() {
    use std::time::Duration;
    let f = Fixture::new().await;
    f.owner("PUT", "/admin/settings", json!({"backup_enabled":false}))
        .await;
    backup::automatic(&f.app).await.unwrap();
    let dir = f.home.path().join("backups");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    let (stop, rx) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(backup::periodic(f.app.clone(), rx));
    tokio::task::yield_now().await;
    f.owner("PUT", "/admin/settings", json!({"backup_enabled":true}))
        .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while f.app.last_backup.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    worker.await.unwrap();
    let path = f.home.path().join("backup-state.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["auto"]["completed"] = json!(state["auto"]["completed"].as_u64().unwrap() - 7200);
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    backup::automatic(&f.app).await.unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    f.owner("PUT", "/admin/settings", json!({"interval_hours":1}))
        .await;
    backup::automatic(&f.app).await.unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_public_existing_directories_without_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let temp = private_home();
    let path = temp.path().join("existing");
    fs::create_dir(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(init(&path).await.is_err());
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    // Simulate the existing private home in the Compose image.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    init(&path).await.unwrap();
    assert!(path.join("data/anki.db").is_file());
}

#[tokio::test]
async fn settings_cookie_requires_origin_and_concurrent_patches_compose() {
    let f = Fixture::new().await;
    let (headers, _) = f
        .send(
            "POST",
            "/session",
            "",
            json!({"token":f.owner}),
            &[("origin", ORIGIN)],
            200,
        )
        .await;
    let cookie = headers[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let path = "/admin/settings";
    f.send(
        "PUT",
        path,
        "",
        json!({"default_limit":8}),
        &[("cookie", cookie)],
        403,
    )
    .await;
    let session_headers = [("cookie", cookie), ("origin", ORIGIN)];
    tokio::join!(
        f.send(
            "PUT",
            path,
            "",
            json!({"default_token_budget":900}),
            &session_headers,
            200
        ),
        f.owner("PUT", path, json!({"retention_weeks":0}))
    );
    let stats = f.overview().await;
    assert_eq!(stats["default_token_budget"], 900);
    assert_eq!(stats["retention_weeks"], 0);
    assert_eq!(stats["default_limit"], 5);
    assert_eq!(stats.as_object().unwrap().len(), 18);
}

impl Fixture {
    async fn merge(&self, body: Value, status: u16) -> Value {
        let key = Uuid::new_v4().to_string();
        self.send(
            "POST",
            "/maintenance/merge",
            &self.owner,
            body,
            &[("idempotency-key", &key)],
            status,
        )
        .await
        .1
    }
    async fn preview(&self, source: &str, target: &str) -> Value {
        let mut request = json!({"source":source,"target":target,"source_revision":1,"target_revision":1,"preview":true});
        let preview = self.merge(request.clone(), 200).await;
        assert!(preview["preview_token"].is_string());
        request["preview_token"] = preview["preview_token"].clone();
        request["content"] = preview["content"].clone();
        request["preview"] = json!(false);
        request
    }
}

#[tokio::test]
async fn only_explicit_owner_post_can_purge_a_merged_source() {
    let f = Fixture::new().await;
    let source = f.create("Source", "normal").await;
    let target = f.create("Target", "normal").await;
    f.merge(f.preview(&source, &target).await, 200).await;
    let guard = [("if-match", "\"2\"")];
    let direct = format!("/memories/{source}");
    let purge = format!("{direct}/purge");
    let target_path = format!("/memories/{target}");
    let (_, edited) = f
        .send(
            "PATCH",
            &target_path,
            &f.owner,
            json!({"content":"new target"}),
            &guard,
            200,
        )
        .await;
    assert_eq!(edited["revision"], 3);
    let agent = f
        .owner("POST", "/admin/credentials", json!({"name":"tester"}))
        .await;
    let confirm = json!({"confirm_merged_source":true});
    f.send(
        "POST",
        &purge,
        agent["token"].as_str().unwrap(),
        confirm.clone(),
        &guard,
        403,
    )
    .await;
    for flag in [true, false] {
        f.send(
            "DELETE",
            &direct,
            &f.owner,
            json!({"confirm_merged_source":flag}),
            &guard,
            400,
        )
        .await;
    }
    f.send("DELETE", &direct, &f.owner, Value::Null, &guard, 409)
        .await;
    f.send(
        "POST",
        &purge,
        &f.owner,
        json!({"confirm_merged_source":"true"}),
        &guard,
        400,
    )
    .await;
    f.send("POST", &purge, &f.owner, confirm.clone(), &[], 428)
        .await;
    f.send(
        "POST",
        &purge,
        &f.owner,
        confirm.clone(),
        &[("if-match", "\"3\"")],
        412,
    )
    .await;
    let result = f
        .send("POST", &purge, &f.owner, confirm, &guard, 200)
        .await
        .1;
    assert_eq!(result["purged"], true);
    f.send("GET", &direct, &f.owner, Value::Null, &[], 404)
        .await;
    assert_eq!(f.owner("GET", &target_path, Value::Null).await, edited);
    f.send(
        "DELETE",
        &target_path,
        &f.owner,
        Value::Null,
        &[("if-match", "\"3\"")],
        200,
    )
    .await;
}

#[tokio::test]
async fn reindex_retry_guidance_is_specific_and_retries_succeed() {
    use std::task::{Context, Waker};
    let f = Fixture::new().await;
    let key = Uuid::new_v4().to_string();
    let headers = [("idempotency-key", key.as_str())];
    let blocker = f
        .app
        .service
        .pool()
        .begin_with("BEGIN IMMEDIATE")
        .await
        .unwrap();
    // Poll once on an idle pool while the write lock is held, reserving the
    // rebuild slot without sleeps or relying on the duration of a rebuild.
    let mut job = Box::pin(f.app.service.execute("owner", "reindex", json!({})));
    assert!(
        job.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    for (path, body) in [("/memories", memory()), ("/admin/reindex", json!({}))] {
        let (reply, error) = f.send("POST", path, &f.owner, body, &headers, 503).await;
        assert_eq!(reply[header::RETRY_AFTER], "3");
        assert_eq!(error["error"]["code"], "reindexing");
        assert_eq!(
            error["error"]["message"],
            "Search reindex in progress. Retry in a few seconds with the same request and idempotency key."
        );
    }
    drop(job);
    blocker.rollback().await.unwrap();
    f.send("POST", "/memories", &f.owner, memory(), &headers, 200)
        .await;
    sqlx::query("CREATE TRIGGER fail_write BEFORE INSERT ON projects BEGIN SELECT RAISE(ABORT,'private detail'); END")
        .execute(f.app.service.pool()).await.unwrap();
    let (reply, error) = f
        .send(
            "POST",
            "/projects",
            &f.owner,
            json!({"name":"test"}),
            &[],
            500,
        )
        .await;
    assert_eq!(error["error"]["message"], "Application operation failed");
    assert!(!reply.contains_key(header::RETRY_AFTER));
}

#[tokio::test]
async fn merge_requires_fresh_preview_when_links_or_content_change() {
    let f = Fixture::new().await;
    let source = f.create("S", "normal").await;
    let target = f.create("T", "normal").await;
    let other = f.create("Other", "normal").await;
    let stale = f.preview(&source, &target).await;
    let mut missing = stale.clone();
    missing.as_object_mut().unwrap().remove("preview_token");
    f.merge(missing, 400).await;
    let mut changed = stale.clone();
    changed["content"] = json!("different proposal");
    f.merge(changed, 412).await;
    f.owner(
        "POST",
        "/relations",
        json!({"source":other,"target":source,"relation":"references"}),
    )
    .await;
    assert_eq!(f.merge(stale, 412).await["error"]["code"], "stale_preview");
    let fresh = f.preview(&source, &target).await;
    let key = Uuid::new_v4().to_string();
    let headers = [("idempotency-key", key.as_str())];
    let receipt = f
        .send(
            "POST",
            "/maintenance/merge",
            &f.owner,
            fresh.clone(),
            &headers,
            200,
        )
        .await
        .1;
    let retry = f
        .send("POST", "/maintenance/merge", &f.owner, fresh, &headers, 200)
        .await
        .1;
    assert_eq!(receipt, retry);
}

#[tokio::test]
async fn export_preflight_includes_wrapper_utf8_projects_memories_and_relations() {
    let f = Fixture::new().await;
    let pool = f.app.service.pool();
    async fn boundary(pool: &sqlx::SqlitePool, expected: usize) {
        let at_limit = transfer::export(pool, expected).await.ok().unwrap();
        assert_eq!(at_limit.len(), expected);
        assert!(transfer::export(pool, expected - 1).await.is_err());
    }
    let size = |data: &Value| serde_json::to_vec(data).unwrap().len();
    let mut expected = json!({"version":"1.0","projects":[],"memories":[],"relations":[]});
    boundary(pool, size(&expected)).await;
    for name in ["Café 🐈", "one \"two\" \\ three"] {
        let project = f.owner("POST", "/projects", json!({"name":name})).await;
        expected["projects"].as_array_mut().unwrap().push(project);
    }
    boundary(pool, size(&expected)).await;
    let a = f.create("L'été", "normal").await;
    let b = f.create("日本語", "normal").await;
    for id in [&a, &b] {
        let entry = f
            .owner("GET", &format!("/memories/{id}"), Value::Null)
            .await;
        expected["memories"].as_array_mut().unwrap().push(entry);
    }
    boundary(pool, size(&expected)).await;
    for relation in ["references", "related_to"] {
        let link = json!({"source":a,"target":b,"relation":relation});
        f.owner("POST", "/relations", link.clone()).await;
        expected["relations"].as_array_mut().unwrap().push(link);
    }
    boundary(pool, size(&expected)).await;
    let archive = f.owner("GET", "/admin/export", Value::Null).await;
    assert_eq!(size(&archive), size(&expected));
    let dest = Fixture::new().await;
    let counts = dest.owner("POST", "/admin/import", archive).await;
    assert_eq!(counts, json!({"projects":2,"imported":2,"relations":2}));
}

#[tokio::test]
async fn malformed_latest_or_earlier_revisions_never_replace_live_data() {
    use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
    let f = Fixture::new().await;
    let id = f.create("Original", "normal").await;
    for (guard, title) in [("\"1\"", "Edited"), ("\"2\"", "Current")] {
        f.send(
            "PATCH",
            &format!("/memories/{id}"),
            &f.owner,
            json!({"title":title}),
            &[("if-match", guard)],
            200,
        )
        .await;
    }
    let intact = f.backup().await;
    f.create("Later", "normal").await;
    f.app.service.pool().close().await;
    let live = f.home.path().join("data/anki.db");
    let before = fs::read(&live).unwrap();
    let bad = f.home.path().join("backups/malformed.db");
    for sql in [
        "UPDATE memory_revisions SET snapshot=json_remove(snapshot,'$.tags') WHERE revision=3",
        "UPDATE memory_revisions SET snapshot=json_remove(snapshot,'$.tags') WHERE revision=1",
        "UPDATE memory_revisions SET snapshot=json_set(snapshot,'$.revision',9) WHERE revision=2",
        "UPDATE memory_revisions SET snapshot=json_set(snapshot,'$.id','other') WHERE revision=1",
        "UPDATE memory_revisions SET snapshot=json_set(snapshot,'$.importance','high') WHERE revision=3",
        "DELETE FROM memory_revisions WHERE revision=2",
    ] {
        fs::copy(&intact, &bad).unwrap();
        let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&bad))
            .await
            .unwrap();
        sqlx::raw_sql("DROP TRIGGER revision_immutable; DROP TRIGGER revision_retained")
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query(sql).execute(&mut db).await.unwrap();
        db.close().await.unwrap();
        f.send(
            "POST",
            "/admin/backup",
            &f.owner,
            json!({"action":"verify","path":bad}),
            &[],
            400,
        )
        .await;
        let error = restore(f.home.path(), &bad).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "invalid Anki snapshot",
            "{sql}: {error:#}"
        );
        assert_eq!(fs::read(&live).unwrap(), before);
    }
    restore(f.home.path(), &intact).await.unwrap();
}

#[tokio::test]
async fn unverified_or_modified_backups_cannot_suppress_a_due_snapshot() {
    let mut f = Fixture::new().await;
    let dir = f.home.path().join("backups");
    let fake = dir.join(format!("anki-auto-123-{}.db", Uuid::new_v4()));
    fs::write(&fake, b"new but unverified").unwrap();
    f.restart().await;
    assert_eq!(f.overview().await["backup_last_success"], 0);
    backup::automatic(&f.app).await.unwrap();
    let good = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p != &fake)
        .unwrap();
    assert!(f.overview().await["backup_last_success"].as_u64().unwrap() > 0);
    f.restart().await;
    backup::automatic(&f.app).await.unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    fs::write(&good, b"damaged after verification").unwrap();
    f.restart().await;
    assert_eq!(f.overview().await["backup_last_success"], 0);
    backup::automatic(&f.app).await.unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    assert!(f.overview().await["backup_last_success"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn review_pages_and_openapi_match_the_wire_contract() {
    let f = Fixture::new().await;
    f.create("One", "normal").await;
    f.create("Two", "normal").await;
    let all = f
        .owner("GET", "/maintenance/review?limit=500", Value::Null)
        .await;
    let items = all["candidates"].as_array().unwrap();
    assert!(items.len() >= 3);
    for (index, expected) in items.iter().enumerate() {
        let page = f
            .owner(
                "GET",
                &format!("/maintenance/review?limit=1&offset={index}"),
                Value::Null,
            )
            .await;
        assert_eq!(&page["candidates"][0], expected);
        if index + 1 < items.len() {
            assert_eq!(page["next_offset"], index + 1);
        } else {
            assert!(page.get("next_offset").is_none());
        }
    }
    let filtered = f
        .owner(
            "GET",
            "/maintenance/review?reason=orphan&offset=1&limit=1",
            Value::Null,
        )
        .await;
    assert_eq!(filtered["candidates"][0]["reason"], "orphan");
    assert!(filtered.get("next_offset").is_none());
    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    let paths = &doc["paths"];
    let params = paths["/api/1.0/maintenance/review"]["get"]["parameters"]
        .as_array()
        .unwrap();
    assert!(
        params
            .iter()
            .any(|p| p["name"] == "offset" && p["schema"]["default"] == 0)
    );
    assert!(params.iter().any(|p| p["name"] == "reason"));
    let post = &paths["/api/1.0/memories/{id}/purge"]["post"];
    assert_eq!(
        post["requestBody"]["content"]["application/json"]["schema"]["properties"]["confirm_merged_source"]
            ["type"],
        "boolean"
    );
    assert!(
        paths["/api/1.0/memories/{id}"]["delete"]
            .get("requestBody")
            .is_none()
    );
    let merge = &paths["/api/1.0/maintenance/merge"]["post"];
    assert_eq!(
        merge["requestBody"]["content"]["application/json"]["schema"]["then"]["required"][0],
        "preview_token"
    );
    assert_eq!(
        merge["responses"]["503"]["headers"]["Retry-After"]["schema"]["example"],
        3
    );
}

mod background;
mod capture;
mod maintenance;
mod overview;
mod projects;

#[tokio::test]
async fn update_checks_are_owner_only_and_can_be_disabled() {
    let mut f = Fixture::new().await;
    assert!(f.app.config.server.check_for_updates);
    let existing: Config = toml::from_str("[server]\nallowed_hosts = []").unwrap();
    assert!(existing.server.check_for_updates);
    fs::write(
        f.home.path().join("config.toml"),
        "[server]\ncheck_for_updates = false\n",
    )
    .unwrap();
    f.restart().await;
    let path = "/admin/updates";
    let agent = f
        .owner("POST", "/admin/credentials", json!({"name":"tester"}))
        .await;
    f.send("GET", path, "", Value::Null, &[], 401).await;
    f.send(
        "GET",
        path,
        agent["token"].as_str().unwrap(),
        Value::Null,
        &[],
        403,
    )
    .await;
    f.send(
        "GET",
        "/admin/updates?url=other",
        &f.owner,
        Value::Null,
        &[],
        400,
    )
    .await;
    assert_eq!(
        f.owner("GET", path, Value::Null).await,
        json!({"installed_version":env!("CARGO_PKG_VERSION"),"latest_tag":null})
    );
    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    let op = &doc["paths"]["/api/1.0/admin/updates"]["get"];
    assert_eq!(op["summary"], "updates (owner only)");
    assert_eq!(op["parameters"], json!([]));
    let schema = &op["responses"]["200"]["content"]["application/json"]["schema"];
    assert_eq!(
        schema["required"],
        json!(["installed_version", "latest_tag"])
    );
    assert_eq!(
        schema["properties"]["latest_tag"]["type"],
        json!(["string", "null"])
    );
}

#[tokio::test]
async fn cancelled_and_excess_update_checks_share_one_bounded_lookup() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{net::TcpListener, sync::Notify};

    let mut f = Fixture::new().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let finish = Arc::new(Notify::new());
    let (count, ready, resume) = (calls.clone(), started.clone(), finish.clone());
    let stub = axum::Router::new().route(
        "/",
        axum::routing::get(move |headers: HeaderMap| async move {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            assert!(!headers.contains_key(header::COOKIE));
            assert_eq!(headers[header::USER_AGENT], "Primexz-anki");
            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                ready.notify_one();
                resume.notified().await;
            }
            axum::Json(json!({"tag_name":"v9.8.7","draft":false,"prerelease":false}))
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    Arc::get_mut(&mut f.app).unwrap().updates.mock_url =
        Some(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });

    let path = "/admin/updates";
    tokio::select! {
        _ = started.notified() => {}
        _ = f.owner("GET",path,Value::Null) => panic!("lookup ended before the mock responded"),
    }
    // Park 16 callers on the abandoned page's lookup. The next check must
    // finish in its first poll, without waiting for the mock or retrying.
    let mut waiting = Vec::new();
    for _ in 0..16 {
        let mut check = Box::pin(f.app.updates.latest_tag());
        assert!(futures_util::poll!(check.as_mut()).is_pending());
        waiting.push(check);
    }
    let mut extra = std::pin::pin!(f.app.updates.latest_tag());
    assert_eq!(
        futures_util::poll!(extra.as_mut()),
        std::task::Poll::Ready(None)
    );
    drop(waiting);
    finish.notify_one();
    assert_eq!(
        f.owner("GET", path, Value::Null).await,
        json!({"installed_version":env!("CARGO_PKG_VERSION"),"latest_tag":"v9.8.7"})
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    server.abort();
}
