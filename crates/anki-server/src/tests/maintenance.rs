use super::*;
use tokio::time::{Duration, sleep, timeout};

impl Fixture {
    pub(super) fn write_provider_config(&self, config: &str) {
        let mut file = private_file(&self.home.path().join("config.toml"), false).unwrap();
        file.set_len(0).unwrap();
        file.write_all(config.as_bytes()).unwrap();
    }
}

#[tokio::test]
async fn only_the_owner_can_control_server_review_and_public_leases_are_retired() {
    let f = Fixture::new().await;
    let status = f.owner("GET", "/status", Value::Null).await;
    assert_eq!(status["maintenance"], false);
    assert_eq!(status["background_maintenance"], true);
    assert_eq!(status["capture"], true);
    let agent = f
        .owner("POST", "/admin/credentials", json!({"name":"reviewer"}))
        .await;
    let token = agent["token"].as_str().unwrap();
    let doc = f.owner("GET", "/openapi.json", Value::Null).await;
    for path in ["/maintenance/claim", "/maintenance/resolve"] {
        assert!(doc["paths"].get(format!("/api/1.0{path}")).is_none());
        for actor in [token, &f.owner] {
            f.send(
                "POST",
                path,
                actor,
                json!({"review_id":Uuid::new_v4().to_string()}),
                &[],
                404,
            )
            .await;
        }
    }
    let base = "/admin/maintenance";
    let schema = &doc["paths"]["/api/1.0/admin/maintenance"]["get"]["responses"]["200"]["content"]
        ["application/json"]["schema"];
    let codes = schema["properties"]["last_error_detail"]["enum"]
        .as_array()
        .unwrap();
    for code in [
        "outside_review",
        "conflicting_actions",
        "protected_change",
        "unsafe_content",
        "invalid_change",
        "change_conflict",
    ] {
        assert!(codes.contains(&json!(code)), "{code}");
    }
    assert!(codes.contains(&Value::Null));
    assert!(
        !schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("last_error_detail"))
    );
    f.send("GET", base, token, Value::Null, &[], 403).await;
    let info = f.owner("GET", base, Value::Null).await;
    assert_eq!(info["state"], "disabled");
    assert_eq!(info["requests_today"], 0);
    for action in ["test", "pause", "resume", "run", "reorganize"] {
        let path = format!("{base}/{action}");
        assert!(doc["paths"][format!("/api/1.0{path}")]["post"].is_object());
        f.send("POST", &path, token, json!({}), &[], 403).await;
        f.send(
            "POST",
            &path,
            &f.owner,
            json!({"base_url":"untrusted"}),
            &[],
            400,
        )
        .await;
    }
}

#[test]
fn schedule_config_has_defaults_and_bounded_positive_overrides() {
    let home = private_home();
    let schedule = Config::load(home.path()).unwrap().maintenance;
    assert_eq!(
        (
            schedule.interval_minutes,
            schedule.daily_hours,
            schedule.weekly_days
        ),
        (15, 24, 7)
    );
    let path = home.path().join("config.toml");
    for invalid in [
        "interval_minutes=0",
        "daily_hours=-1",
        "weekly_days=0",
        "interval_minutes=1441",
        "daily_hours=169",
        "weekly_days=366",
        "unexpected=1",
        "llm.api_key=123",
    ] {
        fs::write(&path, format!("[maintenance]\n{invalid}")).unwrap();
        assert!(Config::load(home.path()).is_err());
    }
    fs::write(path, "[maintenance]\ndaily_hours=48").unwrap();
    let schedule = Config::load(home.path()).unwrap().maintenance;
    assert_eq!(
        (
            schedule.interval_minutes,
            schedule.daily_hours,
            schedule.weekly_days
        ),
        (15, 48, 7)
    );
}

#[test]
fn config_parse_errors_never_reflect_input() {
    let home = private_home();
    let path = home.path().join("config.toml");
    for field in ["unknown='fixture-value'", "api_key='fixture-value"] {
        fs::write(&path, format!("[maintenance.llm]\n{field}")).unwrap();
        let err = Config::load(home.path()).err().unwrap();
        assert_eq!(format!("{err:#}"), "invalid config.toml");
    }
}

#[cfg(unix)]
#[test]
fn provider_key_requires_a_private_regular_file_without_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home = private_home();
    let path = home.path().join("config.toml");
    let other = home.path().join("other");
    let mode = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    assert!(Config::load(home.path()).is_ok());
    assert!(!path.exists());
    fs::write(&path, "[maintenance.llm]\napi_key=''").unwrap();
    mode(0o644);
    assert!(Config::load(home.path()).is_ok());

    // A configured key needs protection even when review is disabled.
    fs::write(&path, "[maintenance.llm]\napi_key='fixture-value'").unwrap();
    for unsafe_mode in [0o644, 0o640, 0o700] {
        mode(unsafe_mode);
        let err = Config::load(home.path()).err().unwrap().to_string();
        assert!(err.contains("chmod 600"));
        assert!(!err.contains("fixture-value"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            unsafe_mode
        );
    }
    for private_mode in [0o400, 0o600] {
        mode(private_mode);
        assert!(Config::load(home.path()).is_ok());
    }
    fs::hard_link(&path, &other).unwrap();
    assert!(Config::load(home.path()).is_err());
    fs::remove_file(&path).unwrap();
    symlink(&other, &path).unwrap();
    assert!(Config::load(home.path()).is_err());
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(Config::load(home.path()).is_err());
}

#[tokio::test]
async fn worker_drains_backlog_and_cancels_even_while_waiting_for_a_backup() {
    let mut f = Fixture::new().await;
    fs::write(
        f.home.path().join("config.toml"),
        "[maintenance]\ninterval_minutes=1",
    )
    .unwrap();
    f.restart().await;
    let pool = f.app.service.pool();
    // Only the configured minute interval is due. There is more than one
    // cleanup page of expired reviews, and no new work between pages.
    sqlx::raw_sql(
        "UPDATE maintenance_schedule SET incremental=unixepoch()-120,daily=unixepoch(),weekly=unixepoch();
         WITH RECURSIVE ids(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM ids WHERE i<513)
         INSERT INTO maintenance_reviews(review_id,actor,claim_hash,expires_at,assignments,applied)
         SELECT printf('fixture-%d',i),'owner',zeroblob(32),0,'[]',0 FROM ids"
    ).execute(pool).await.unwrap();
    let (stop, rx) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    timeout(Duration::from_secs(8), async {
        while sqlx::query_scalar::<_, i64>("SELECT count(*) FROM maintenance_reviews")
            .fetch_one(pool)
            .await
            .unwrap()
            != 0
        {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();

    let _guard = f.app.backup_lock.lock().await;
    let (stop, rx) = tokio::sync::oneshot::channel();
    let worker = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    tokio::task::yield_now().await;
    stop.send(()).unwrap();
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
}

async fn with_loopback(
    router: axum::Router,
    limits: &str,
) -> (Fixture, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut f = Fixture::new().await;
    f.write_provider_config(&format!(
        r#"
        [maintenance]
        enabled=true
        [maintenance.llm]
        base_url="http://{address}/v1"
        model="loopback"
        api_key="fixture-review-key"
        [maintenance.limits]
        request_timeout_seconds=5
        {limits}
    "#
    ));
    f.restart().await;
    (f, server)
}

#[tokio::test]
async fn paused_worker_cancels_pending_http_and_releases_leases() {
    let started = Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || async move {
            signal.notify_one();
            std::future::pending::<()>().await
        }),
    );
    let (f, server) = with_loopback(router, "concurrency=1").await;
    let memory = json!({"kind":"preference","title":"Style","content":"Prefer concise replies.","project_id":null});
    f.send(
        "POST",
        "/memories",
        &f.owner,
        memory,
        &[("idempotency-key", &Uuid::new_v4().to_string())],
        200,
    )
    .await;
    f.owner("POST", "/admin/maintenance/run", json!({})).await;
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(state["state"], "running");
    f.send(
        "POST",
        "/admin/maintenance/test",
        &f.owner,
        json!({}),
        &[],
        409,
    )
    .await;
    f.owner("POST", "/admin/maintenance/pause", json!({})).await;
    let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(state["state"], "paused");
    assert_eq!(state["requests_today"], 1);
    assert_eq!(state["pending"], 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM maintenance_locks")
            .fetch_one(f.app.service.pool())
            .await
            .unwrap(),
        0
    );
    stop.send(()).unwrap();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    server.abort();
}

#[tokio::test]
async fn racing_probes_share_atomic_quota_and_cannot_follow_redirects() {
    use axum::{response::Redirect, routing::post};
    let sent = Arc::new(AtomicU64::default());
    let seen = sent.clone();
    let router = axum::Router::new()
        .route(
            "/v1/chat/completions",
            post(move || async move {
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Redirect::temporary("/private?key=redacted")
            }),
        )
        .route("/private", post(|| async { skip_response() }));
    let (f, server) = with_loopback(router, "concurrency=2\ndaily_requests=1").await;
    let call = || async {
        let request = Request::post("/api/1.0/admin/maintenance/test")
            .header(header::HOST, HOST)
            .header(header::AUTHORIZATION, format!("Bearer {}", f.owner))
            .body(Body::empty())
            .unwrap();
        api::router(f.app.clone())
            .oneshot(request)
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    let (a, b) = tokio::join!(call(), call());
    assert!(matches!((a, b), (429, 503) | (503, 429)));
    assert_eq!(sent.load(std::sync::atomic::Ordering::Relaxed), 1);
    let status = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(status["requests_today"], 1);
    assert_eq!(status["last_error"], "provider_unavailable");
    assert!(status["last_error_detail"].is_null());
    assert!(!status.to_string().contains("redacted"));
    server.abort();
}

#[tokio::test]
async fn provider_cannot_echo_the_configured_key_in_a_json_escape() {
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|| async {
            axum::Json(json!({"choices":[{"message":{"role":"assistant",
            "content":r#"{"actions":[{"action":"skip","reason":"prefix fixture\u002dreview-key suffix"}]}"#
        },"finish_reason":"stop"}]}))
        }),
    );
    let (f, server) = with_loopback(router, "").await;
    let (_, response) = f
        .send(
            "POST",
            "/admin/maintenance/test",
            &f.owner,
            json!({}),
            &[],
            503,
        )
        .await;
    let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(state["last_error"], "invalid_provider_response");
    assert_eq!(state["last_error_detail"], "invalid_actions");
    assert!(response.get("last_error_detail").is_none());
    for value in [response, state] {
        assert!(!value.to_string().contains("fixture-review-key"));
        assert!(!value.to_string().contains("prefix"));
    }
    server.abort();
}

fn skip_response() -> axum::Json<Value> {
    axum::Json(json!({"choices":[{"finish_reason":"stop",
        "message":{"role":"assistant","content":r#"{"actions":[{"action":"skip","reason":"ok"}]}"#}
    }]}))
}

async fn process_until_pending(f: &Fixture, pending: i64) {
    f.owner("POST", "/admin/maintenance/run", json!({})).await;
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    timeout(Duration::from_secs(8), async {
        loop {
            let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
            if state["pending"] == pending && state["state"] != "running" {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn overflow_is_scoped_to_one_anchor_and_model_and_clears_after_success() {
    use axum::{http::StatusCode, routing::post};
    let sent = Arc::new(AtomicU64::default());
    let seen = sent.clone();
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            if seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                (StatusCode::PAYLOAD_TOO_LARGE, axum::Json(json!({})))
            } else {
                (StatusCode::OK, skip_response())
            }
        }),
    );
    let (mut f, server) = with_loopback(router, "daily_requests=3").await;
    for name in ["North", "South"] {
        let project = f.owner("POST", "/projects", json!({"name":name})).await;
        let memory = json!({"project_id":project["id"],"title":name,
            "content":"A complete long Markdown paragraph.\n".repeat(300)});
        f.send(
            "POST",
            "/memories",
            &f.owner,
            memory,
            &[("idempotency-key", &Uuid::new_v4().to_string())],
            200,
        )
        .await;
    }
    // Both unrelated notes would exceed the reduced input budget.
    process_until_pending(&f, 1).await;
    let pool = f.app.service.pool();
    let (cap, delay): (i64, i64) = sqlx::query_as(
        "SELECT input_cap,due_at-unixepoch() FROM maintenance_input_limits
         JOIN background_jobs USING(memory_id)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(cap < 3500);
    // Retrying an indivisible anchor immediately would resend identical data.
    assert!(delay > 86000);
    assert_eq!(sent.load(std::sync::atomic::Ordering::Relaxed), 2);
    let path = f.home.path().join("config.toml");
    let changed = fs::read_to_string(&path)
        .unwrap()
        .replace("loopback", "different-model");
    f.write_provider_config(&changed);
    f.restart().await;
    process_until_pending(&f, 0).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM maintenance_input_limits")
            .fetch_one(f.app.service.pool())
            .await
            .unwrap(),
        0
    );
    assert_eq!(sent.load(std::sync::atomic::Ordering::Relaxed), 3);
    server.abort();
}

#[tokio::test]
async fn rejected_completions_preserve_reported_usage_across_restarts() {
    let truncated = json!({
        "role":"assistant",
        "content":r#"{"actions":[{"action":"skip","reason":"private-reply"}]}"#
    });
    for (finish, message, detail) in [
        ("length", truncated, "truncated"),
        (
            "length",
            json!({"role":"assistant","content":null}),
            "truncated",
        ),
        (
            "content_filter",
            json!({"role":"assistant","content":null}),
            "refused",
        ),
        (
            "stop",
            json!({"role":"assistant","content":null,"refusal":"private-reply"}),
            "refused",
        ),
        (
            "stop",
            json!({"role":"assistant","refusal":"private-reply"}),
            "refused",
        ),
        (
            "stop",
            json!({"role":"assistant","content":{"text":"private-reply"}}),
            "invalid_envelope",
        ),
        (
            "stop",
            json!({"role":"assistant","content":null}),
            "invalid_envelope",
        ),
        (
            "stop",
            json!({"role":"assistant","content":" \n "}),
            "empty_content",
        ),
        (
            "stop",
            json!({"role":"assistant","content":"private-reply"}),
            "invalid_json",
        ),
        (
            "stop",
            json!({"role":"assistant","content":"{\"actions\":[]}"}),
            "invalid_actions",
        ),
    ] {
        check_rejected_usage(finish, message, detail).await;
    }
}

async fn check_rejected_usage(finish: &'static str, message: Value, detail: &str) {
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || async move {
            axum::Json(json!({
                "choices":[{"finish_reason":finish,"message":message}],
                "usage":{"prompt_tokens":137,"completion_tokens":8192}
            }))
        }),
    );
    let (mut f, server) = with_loopback(router, "").await;
    let (_, error) = f
        .send(
            "POST",
            "/admin/maintenance/test",
            &f.owner,
            json!({}),
            &[],
            503,
        )
        .await;
    server.abort();
    f.restart().await;
    let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(state["last_error"], "invalid_provider_response");
    assert_eq!(state["last_error_detail"], detail);
    assert_eq!(state["requests_today"], 1);
    assert_eq!(state["input_tokens"], 137);
    assert_eq!(state["output_tokens"], 8192);
    for value in [error, state] {
        assert!(!value.to_string().contains("private-reply"));
    }
}

#[tokio::test]
async fn failed_probe_does_not_change_the_next_review_prompt() {
    let (send, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
            let synthetic = body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("\"synthetic\":true");
            send.send(body).unwrap();
            if synthetic {
                axum::Json(json!({"choices":[{"finish_reason":"stop",
                    "message":{"role":"assistant","content":"private-reply"}}],
                    "usage":{"prompt_tokens":42,"completion_tokens":12}}))
            } else {
                skip_response()
            }
        }),
    );
    let (mut f, server) = with_loopback(router, "daily_requests=2").await;
    f.send(
        "POST",
        "/admin/maintenance/test",
        &f.owner,
        json!({}),
        &[],
        503,
    )
    .await;
    let first = requests.try_recv().unwrap();
    f.restart().await;
    f.send(
        "POST",
        "/admin/maintenance/run",
        &f.owner,
        json!({}),
        &[],
        503,
    )
    .await;
    assert!(requests.try_recv().is_err());
    f.send("POST","/memories",&f.owner,
        json!({"title":"Reports","content":"Prefer compact tables.","kind":"preference","project_id":null}),
        &[("idempotency-key",&Uuid::new_v4().to_string())],200).await;
    sqlx::query("UPDATE maintenance_provider SET retry_at=0")
        .execute(f.app.service.pool())
        .await
        .unwrap();
    process_until_pending(&f, 0).await;
    let retry = requests.try_recv().unwrap();
    assert!(requests.try_recv().is_err());
    let system = retry["messages"][0]["content"].as_str().unwrap();
    assert_eq!(system, first["messages"][0]["content"]);
    assert!(!retry.to_string().contains("private-reply"));
    let user = retry["messages"][1]["content"].as_str().unwrap();
    let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(state["requests_today"], 2);
    assert_eq!(
        state["input_tokens"],
        42 + (system.len() + user.len()).div_ceil(3)
    );
    assert!(state["last_error"].is_null());
    assert!(state["last_error_detail"].is_null());
    server.abort();
}

#[tokio::test]
async fn rejection_details_are_optional_and_unknown_stored_errors_are_hidden() {
    let f = Fixture::new().await;
    for (stored, expected) in [
        ("proposal_rejected", json!("proposal_rejected")),
        (
            "invalid_provider_response",
            json!("invalid_provider_response"),
        ),
        ("private-reply", Value::Null),
    ] {
        sqlx::query("UPDATE maintenance_provider SET last_error=?")
            .bind(stored)
            .execute(f.app.service.pool())
            .await
            .unwrap();
        let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
        assert_eq!(state["last_error"], expected);
        assert!(state["last_error_detail"].is_null());
        assert!(!state.to_string().contains("private-reply"));
    }
}

#[tokio::test]
async fn rejected_review_is_charged_and_deferred_without_blocking_a_probe() {
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(|axum::Json(body): axum::Json<Value>| async move {
            let input:Value=serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
            let content = if input["synthetic"]==true {
                r#"{"actions":[{"action":"skip","reason":"ok"}]}"#
            } else {
                r#"{"actions":[{"action":"archive","source":"outside","reason":"obsolete"}]}"#
            };
            axum::Json(json!({
                "choices":[{"finish_reason":"stop","message":{"role":"assistant","content":content}}],
                "usage":{"prompt_tokens":42,"completion_tokens":12}
            }))
        }),
    );
    let (f, server) = with_loopback(router, "daily_requests=3").await;
    f.send("POST","/memories",&f.owner,
        json!({"title":"Reports","content":"Prefer compact tables.","kind":"preference","project_id":null}),
        &[("idempotency-key",&Uuid::new_v4().to_string())],200).await;
    f.owner("POST", "/admin/maintenance/run", json!({})).await;
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    timeout(Duration::from_secs(5), async {
        loop {
            let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
            if state["state"] != "running" && state["last_error"] == "proposal_rejected" {
                assert_eq!(state["requests_today"], 1);
                assert_eq!(state["input_tokens"], 42);
                assert_eq!(state["output_tokens"], 12);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let (defer,failures,retry):(i64,i64,i64)=sqlx::query_as(
        "SELECT due_at-unixepoch(),failures,retry_at FROM background_jobs CROSS JOIN maintenance_provider"
    ).fetch_one(f.app.service.pool()).await.unwrap();
    assert!(defer > 86000);
    assert_eq!((failures, retry), (0, 0));
    f.owner("POST", "/admin/maintenance/test", json!({})).await;
    let state = f.owner("GET", "/admin/maintenance", Value::Null).await;
    assert_eq!(state["requests_today"], 2);
    assert_eq!(state["input_tokens"], 84);
    assert_eq!(state["output_tokens"], 24);
    assert_eq!(state["pending"], 1);
    stop.send(()).unwrap();
    task.await.unwrap();
    server.abort();
}

#[tokio::test]
async fn stale_neighbor_blocks_dispatch_and_quota_charge() {
    use std::sync::atomic::Ordering;
    let calls = Arc::new(AtomicU64::default());
    let seen = calls.clone();
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || async move {
            seen.fetch_add(1, Ordering::Relaxed);
            skip_response()
        }),
    );
    let (f, server) = with_loopback(router, "daily_requests=1").await;
    let pool = f.app.service.pool();
    let project = f.owner("POST", "/projects", json!({"name":"Guard"})).await;
    let mut ids = Vec::new();
    for title in ["Quartz writes", "Quartz recovery"] {
        let item = f
            .send(
                "POST",
                "/memories",
                &f.owner,
                json!({"project_id":project["id"], "title":title, "content":title}),
                &[("idempotency-key", &Uuid::new_v4().to_string())],
                200,
            )
            .await
            .1;
        ids.push(item["id"].clone());
    }
    f.owner(
        "POST",
        "/relations",
        json!({
            "source":ids[0],"target":ids[1],"relation":"references"
        }),
    )
    .await;
    f.app.service.maintenance_control("run").await.unwrap();
    // Deterministically pin only the neighbor after lease acquisition, before
    // the worker can reserve quota. No sleep-based race with the network.
    sqlx::raw_sql(
        "CREATE TRIGGER pin_after_lease AFTER INSERT ON maintenance_locks
         WHEN NEW.memory_id != (SELECT anchor FROM background_reviews WHERE review_id=NEW.review_id)
         BEGIN
             UPDATE memories SET importance='pinned' WHERE id=NEW.memory_id;
         END;",
    )
    .execute(pool)
    .await
    .unwrap();
    let (stop, rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    timeout(Duration::from_secs(5), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM memories WHERE importance='pinned')
               AND NOT EXISTS(SELECT 1 FROM maintenance_locks)",
        )
        .fetch_one(pool)
        .await
        .unwrap()
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    task.await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        f.owner("GET", "/admin/maintenance", Value::Null).await["requests_today"],
        0
    );
    f.owner("POST", "/admin/maintenance/pause", json!({})).await;
    f.owner("POST", "/admin/maintenance/test", json!({})).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    server.abort();
}
