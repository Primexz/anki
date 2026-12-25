//! Exercise the real HTTP router, worker and database with only a loopback provider.
use super::*;
use axum::{Json, Router, http::StatusCode, routing::post};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::{Duration, timeout},
};

const ADMIN: &str = "/admin/maintenance";
const MODEL: &str = "fixture-model";
const API_KEY: &str = "synthetic-review-key";
const CANARY: &str = "private_provider_detail_7492";

struct Provider {
    url: String,
    requests: mpsc::UnboundedReceiver<(HeaderMap, Value)>,
    reply: Arc<Semaphore>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Provider {
    async fn start(status: StatusCode, response: Value) -> Self {
        Self::respond_with(status, move |_| response.clone()).await
    }

    async fn respond_with(
        status: StatusCode,
        respond: impl Fn(&Value) -> Value + Clone + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, requests) = mpsc::unbounded_channel();
        let reply = Arc::new(Semaphore::new(1));
        let gate = reply.clone();
        let router = Router::new().route(
            "/v1/chat/completions",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    let response = respond(&body);
                    tx.send((headers, body)).unwrap();
                    let _permit = gate.acquire().await.unwrap();
                    (status, Json(response))
                },
            ),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            requests,
            reply,
            task,
        }
    }

    fn message(content: String) -> Value {
        json!({
            "choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":357,"completion_tokens":48,"total_tokens":405}
        })
    }

    async fn completion(content: String) -> Self {
        Self::start(StatusCode::OK, Self::message(content)).await
    }

    async fn configure(&self, f: &mut Fixture, enabled: bool, daily: u32) {
        f.write_provider_config(&format!(
            r#"
            [maintenance]
            enabled = {enabled}
            [maintenance.llm]
            base_url = "{}"
            model = "{MODEL}"
            api_key = "{API_KEY}"
            [maintenance.limits]
            daily_requests = {daily}
            request_timeout_seconds = 5
        "#,
            self.url
        ));
        f.restart().await;
    }

    fn request(&mut self, f: &Fixture) -> Value {
        let (headers, body) = self.requests.try_recv().expect("expected provider request");
        assert_eq!(
            headers[header::AUTHORIZATION].to_str().unwrap(),
            format!("Bearer {API_KEY}")
        );
        assert_eq!(body["model"], MODEL);
        assert_eq!(body["max_tokens"], 8192);
        assert_eq!(body["response_format"]["type"], "json_object");
        assert!(!body.to_string().contains(&f.owner));
        assert!(!body.to_string().contains(API_KEY));
        let messages = body["messages"].as_array().unwrap();
        assert!(messages.iter().any(|m| m["role"] == "system"));
        let user = messages.iter().find(|m| m["role"] == "user").unwrap();
        serde_json::from_str(user["content"].as_str().unwrap()).unwrap()
    }
}

async fn status(f: &Fixture) -> Value {
    f.owner("GET", ADMIN, Value::Null).await
}

async fn control(f: &Fixture, action: &str) {
    assert!(
        f.owner("POST", &format!("{ADMIN}/{action}"), json!({}))
            .await
            .is_object()
    );
}

async fn run_until(f: &Fixture, done: impl Fn(&Value) -> bool) -> Value {
    let (stop, rx) = oneshot::channel();
    let task = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    let mut current = Value::Null;
    let result = timeout(Duration::from_secs(10), async {
        loop {
            current = status(f).await;
            if done(&current) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    stop.send(()).unwrap();
    timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_ok(), "worker timed out, last status {current}");
    current
}

fn uuid() -> String {
    Uuid::new_v4().to_string()
}

impl Fixture {
    async fn post_capture(&self, token: &str, key: &str, body: Value, expected: u16) -> Value {
        self.send(
            "POST",
            "/capture",
            token,
            body,
            &[("idempotency-key", key)],
            expected,
        )
        .await
        .1
    }
}

async fn capture_pair(f: &Fixture, name: &str) -> Value {
    let batch = json!({"project_name":name, "memories":[
        {"kind":"fact","title":"Quartz journal","tags":["journal"],
         "content":format!("{name} Quartz journal records each write.")},
        {"kind":"procedure","title":"Quartz recovery","tags":["journal"],
         "content":format!("Replay the {name} Quartz journal during recovery.")}
    ]});
    let key = uuid();
    let receipt = f.post_capture(&f.owner, &key, batch.clone(), 200).await;
    assert_eq!(receipt["saved"], 2);
    assert_eq!(f.post_capture(&f.owner, &key, batch, 200).await, receipt);
    receipt
}

async fn searchable(f: &Fixture, pair: &Value) {
    let result = f
        .owner(
            "POST",
            "/search",
            json!({
                "query":"Quartz", "project":pair["project_id"], "semantic":false
            }),
        )
        .await;
    let hits = result["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    for id in pair["ids"].as_array().unwrap() {
        assert!(hits.iter().any(|m| m["id"] == *id));
    }
}

async fn assert_budget_boundary(path: &str) {
    let f = Fixture::new().await;
    let id = f.create("Quartz", "normal").await;
    let query = |budget: u64| json!({"query":"Quartz","budget":budget,"semantic":false});
    let reply = f.owner("POST", path, query(100_000)).await;
    assert_eq!(reply["budget"]["requested"], 100_000, "{path}");
    assert_eq!(reply["results"][0]["id"], id, "{path}");
    let (_, error) = f
        .send("POST", path, &f.owner, query(100_001), &[], 400)
        .await;
    assert_eq!(error["error"]["code"], "invalid_request", "{path}");
}

#[tokio::test]
async fn search_rejects_budgets_above_the_public_maximum() {
    assert_budget_boundary("/search").await;
}

#[tokio::test]
async fn recall_rejects_budgets_above_the_public_maximum() {
    assert_budget_boundary("/recall").await;
}

#[tokio::test]
async fn agent_capabilities_and_owner_status_are_separate() {
    let f = Fixture::new().await;
    let credential = f
        .owner("POST", "/admin/credentials", json!({"name":"writer"}))
        .await;
    let agent = credential["token"].as_str().unwrap();
    for (method, path, input) in [
        ("GET", "/status", Value::Null),
        (
            "POST",
            "/recall",
            json!({"query":"Quartz","semantic":false}),
        ),
    ] {
        let (_, reply) = f.send(method, path, agent, input, &[], 200).await;
        assert_eq!(reply["capture"], true);
        assert_eq!(reply["maintenance"], false);
        assert_eq!(reply["background_maintenance"], true);
    }
    f.send("GET", ADMIN, "", Value::Null, &[], 401).await;
    f.send("GET", ADMIN, agent, Value::Null, &[], 403).await;
    f.send(
        "GET",
        &format!("{ADMIN}/status"),
        &f.owner,
        Value::Null,
        &[],
        404,
    )
    .await;
    // The disabled provider must not hide an authorization failure.
    f.send("POST", &format!("{ADMIN}/test"), agent, json!({}), &[], 403)
        .await;
    let initial = status(&f).await;
    assert_eq!(initial["state"], "disabled");
    assert_eq!(initial["enabled"], false);
    assert_eq!(initial["paused"], false);
    assert_eq!(initial["daily_requests"], 100);
    assert_eq!(initial["context_window"], 128000);
    for field in [
        "pending",
        "links_created",
        "updated",
        "merged",
        "archived",
        "requests_today",
        "input_tokens",
        "output_tokens",
        "average_context_tokens",
        "peak_context_tokens",
    ] {
        assert_eq!(initial[field], 0, "{field}");
    }
    for field in [
        "last_success_at",
        "oldest_pending_at",
        "model",
        "provider_host",
        "last_error",
    ] {
        assert_eq!(initial.get(field), Some(&Value::Null), "{field}");
    }
    assert!(initial.get("next_run_at").is_some());
}

#[tokio::test]
async fn capture_hints_are_bounded_idempotent_and_need_no_new_project_notes() {
    let f = Fixture::new().await;
    let pair = capture_pair(&f, "Local").await;
    let key = uuid();
    let agent = f
        .owner("POST", "/admin/credentials", json!({"name":"capture"}))
        .await;
    let token = agent["token"].as_str().unwrap();
    let body = json!({"memories":[], "focus_ids":pair["ids"]});
    let receipt = f.post_capture(token, &key, body.clone(), 200).await;
    assert_eq!(receipt["saved"], 0);
    assert_eq!(receipt["ids"], json!([]));
    assert_eq!(f.post_capture(token, &key, body, 200).await, receipt);
    f.post_capture(
        token,
        &key,
        json!({"memories":[], "focus_ids":[pair["ids"][0]]}),
        409,
    )
    .await;
    f.post_capture(
        token,
        &uuid(),
        json!({"memories":[], "focus_ids":vec![&pair["ids"][0];9]}),
        400,
    )
    .await;
    let prefs = json!({"memories":[{"kind":"preference","title":"Layout","content":"Prefer compact tables."}],
        "focus_ids":[pair["ids"][0]]});
    let pref = f.post_capture(token, &uuid(), prefs, 200).await;
    assert_eq!(pref["saved"], 1);
    assert!(pref["project_id"].is_null());
    searchable(&f, &pair).await;
}

fn skip() -> String {
    json!({"actions":[{"action":"skip", "reason":"No change needed"}]}).to_string()
}

#[tokio::test]
async fn missing_or_invalid_key_prevents_dispatch_and_quota_use() {
    let mut f = Fixture::new().await;
    let provider = Provider::completion(skip()).await;
    for key in [
        "",
        "api_key = ''",
        "api_key = '   '",
        "api_key = 'bad key'",
        r#"api_key = "bad\nkey""#,
    ] {
        f.write_provider_config(&format!(
            r#"[maintenance]
                enabled = true
                [maintenance.llm]
                base_url = "{}"
                model = "{MODEL}"
                {key}"#,
            provider.url
        ));
        f.restart().await;
        f.send(
            "POST",
            "/admin/maintenance/test",
            &f.owner,
            json!({}),
            &[],
            503,
        )
        .await;
        let state = status(&f).await;
        assert_eq!(state["state"], "unavailable");
        assert_eq!(state["last_error"], "provider_not_configured");
        assert_eq!(state["requests_today"], 0);
        assert!(provider.requests.is_empty());
    }
}

#[tokio::test]
async fn disabled_reviews_keep_local_checks_and_only_explicit_probe_sends_synthetic_data() {
    let mut f = Fixture::new().await;
    let mut provider = Provider::completion(skip()).await;
    provider.configure(&mut f, false, 100).await;
    let pair = capture_pair(&f, "LocalOnly").await;
    searchable(&f, &pair).await;
    // Make the jobs ready even while disabled. Wait for the worker's local
    // consistency pass instead of depending on the wall-clock poll interval.
    f.app.service.maintenance_control("run").await.unwrap();
    let (stop, rx) = oneshot::channel();
    let worker = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    timeout(Duration::from_secs(5), async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT incremental>0 AND weekly>0 FROM maintenance_schedule",
        )
        .fetch_one(f.app.service.pool())
        .await
        .unwrap()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    worker.await.unwrap();
    assert!(provider.requests.is_empty());
    assert_eq!(status(&f).await["requests_today"], 0);
    control(&f, "test").await;
    let probe = provider.request(&f);
    assert_eq!(probe["synthetic"], true);
    let wire = probe.to_string();
    for private in [
        "LocalOnly",
        "Quartz",
        &f.owner,
        pair["ids"][0].as_str().unwrap(),
    ] {
        assert!(!wire.contains(private));
    }
    assert!(provider.requests.is_empty());
    let after = status(&f).await;
    assert_eq!(after["state"], "disabled");
    assert_eq!(after["requests_today"], 1);
    assert_eq!(after["pending"], 2);
}

#[tokio::test]
async fn pause_invalidates_an_inflight_review_and_resume_obtains_a_new_lease() {
    let mut f = Fixture::new().await;
    let mut provider = Provider::completion(skip()).await;
    provider.configure(&mut f, true, 100).await;
    let pair = capture_pair(&f, "Interrupt").await;
    let hold = provider.reply.acquire().await.unwrap();
    control(&f, "run").await;
    let (stop, rx) = oneshot::channel();
    let worker = tokio::spawn(crate::maintenance::periodic(f.app.clone(), rx));
    let (_, body) = timeout(Duration::from_secs(5), provider.requests.recv())
        .await
        .unwrap()
        .unwrap();
    let first: Value =
        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(status(&f).await["state"], "running");
    // Probes share the concurrency limit. Local reads and owner controls must
    // still work while the remote response is blocked.
    f.send(
        "POST",
        &format!("{ADMIN}/test"),
        &f.owner,
        json!({}),
        &[],
        409,
    )
    .await;
    searchable(&f, &pair).await;
    control(&f, "pause").await;
    stop.send(()).unwrap();
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
    let paused = status(&f).await;
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["pending"], 2);
    assert_eq!(paused["requests_today"], 1);
    assert!(paused["last_success_at"].is_null());
    drop(hold);
    control(&f, "resume").await;
    let result = run_until(&f, |s| s["pending"] == 0 && s["state"] == "idle").await;
    assert_eq!(result["requests_today"], 2);
    let second = provider.request(&f);
    assert_ne!(first["review_id"], second["review_id"]);
}

#[tokio::test]
async fn missing_provider_does_not_block_capture_or_search() {
    let mut f = Fixture::new().await;
    fs::write(
        f.home.path().join("config.toml"),
        "[maintenance]\nenabled = true\n",
    )
    .unwrap();
    f.restart().await;
    let pair = capture_pair(&f, "Offline").await;
    searchable(&f, &pair).await;
    let state = status(&f).await;
    assert_eq!(state["enabled"], true);
    assert_eq!(state["state"], "unavailable");
    assert_eq!(state["requests_today"], 0);
    assert_eq!(state["pending"], 2);
}

#[tokio::test]
async fn reorganize_links_preexisting_notes_and_records_sanitized_activity_and_usage() {
    let mut f = Fixture::new().await;
    let pair = capture_pair(&f, "Historical").await;
    let ids = &pair["ids"];
    let edge = json!({"source":ids[1],"target":ids[0],"relation":"references"});
    let mut action = edge.clone();
    action["action"] = json!("link");
    action["reason"] = json!(CANARY);
    let mut provider = Provider::completion(json!({"actions":[action]}).to_string()).await;
    provider.configure(&mut f, true, 1).await;
    control(&f, "pause").await;
    f.restart().await;
    let paused = status(&f).await;
    assert_eq!(paused["paused"], true);
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["model"], MODEL);
    assert_eq!(paused["provider_host"], "127.0.0.1");
    assert_eq!(paused["pending"], 2);
    assert!(paused["oldest_pending_at"].as_str().unwrap().ends_with('Z'));
    control(&f, "resume").await;
    control(&f, "reorganize").await;
    let result = run_until(&f, |s| {
        s["state"] != "running"
            && (s["last_error"].is_string()
                || (s["links_created"] == 1 && s["output_tokens"] == 48))
    })
    .await;
    assert_eq!(result["last_error"], Value::Null, "{result}");
    assert_eq!(result["pending"], 0);
    assert_eq!(result["requests_today"], 1);
    assert_eq!(result["daily_requests"], 1);
    assert_eq!(result["input_tokens"], 357);
    assert_eq!(result["output_tokens"], 48);
    assert_eq!(result["links_created"], 1);
    assert_eq!(result["average_context_tokens"], 357);
    assert_eq!(result["peak_context_tokens"], 357);
    assert!(result["last_success_at"].as_str().unwrap().ends_with('Z'));
    let review = provider.request(&f);
    assert!(review["review_id"].is_string());
    assert!(ids.as_array().unwrap().contains(&review["anchor"]));
    assert_eq!(review["relations"], json!([]));
    let memories = review["memories"].as_array().unwrap();
    assert_eq!(memories.len(), 2);
    for m in memories {
        assert!(ids.as_array().unwrap().contains(&m["id"]));
        assert!(m["content"].as_str().unwrap().contains("Historical"));
        assert_eq!(m["revision"], 1);
        assert!(m["graph_version"].is_number());
    }
    let graph = f
        .owner("GET", "/graph?all_projects=true", Value::Null)
        .await;
    assert_eq!(graph["edges"], json!([edge]));
    let log = f
        .owner("GET", "/activity?all_projects=true", Value::Null)
        .await;
    let event = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["operation"] == "relations.create")
        .unwrap();
    assert_eq!(event["actor"], "maintenance");
    assert_eq!(event["details"]["automatic"], true);
    assert!(!event["details"]["reason"].as_str().unwrap().is_empty());
    assert!(!log.to_string().contains(CANARY));
    // The local quota must survive process restarts and block even explicit probes.
    f.restart().await;
    let after = status(&f).await;
    assert_eq!(after["requests_today"], 1);
    assert_eq!(after["links_created"], 1);
    assert_eq!(after["state"], "rate_limited");
    f.send(
        "POST",
        &format!("{ADMIN}/test"),
        &f.owner,
        json!({}),
        &[],
        429,
    )
    .await;
    assert!(provider.requests.is_empty());
}

#[tokio::test]
async fn existing_link_reviews_finish_once_without_changing_the_graph_or_activity() {
    for manual in [true, false] {
        let mut f = Fixture::new().await;
        let pair = capture_pair(&f, "Linked").await;
        let ids = &pair["ids"];
        let edge = json!({"source":ids[1],"target":ids[0],"relation":"references"});
        let mut link = edge.clone();
        link["action"] = json!("link");
        link["reason"] = json!(CANARY);
        let mut provider = Provider::completion(json!({"actions":[link]}).to_string()).await;
        provider.configure(&mut f, true, 10).await;
        if manual {
            f.owner("POST", "/relations", edge.clone()).await;
        } else {
            control(&f, "run").await;
            run_until(&f, |s| s["state"] == "idle" && s["links_created"] == 1).await;
            provider.request(&f);
        }
        let before = status(&f).await;
        let activity = f
            .owner("GET", "/activity?all_projects=true", Value::Null)
            .await;
        control(&f, "reorganize").await;
        let done = run_until(&f, |s| {
            s["state"] != "running" && (s["pending"] == 0 || s["last_error"].is_string())
        })
        .await;
        assert_eq!(done["last_error"], Value::Null, "{done}");
        assert_eq!(done["last_error_detail"], Value::Null);
        assert_eq!(done["pending"], 0);
        assert!(done["last_success_at"].is_string());
        assert_eq!(done["links_created"], before["links_created"]);
        // The two reviews may straddle midnight UTC.
        let usage: (i64, i64, i64) = sqlx::query_as(
            "SELECT sum(requests), sum(input_tokens), sum(output_tokens) FROM maintenance_usage",
        )
        .fetch_one(f.app.service.pool())
        .await
        .unwrap();
        let requests = if manual { 1 } else { 2 };
        assert_eq!(usage, (requests, requests * 357, requests * 48));
        assert_eq!(provider.request(&f)["relations"], json!([edge]));
        assert!(provider.requests.is_empty());
        assert_eq!(
            f.owner("GET", "/graph?all_projects=true", Value::Null)
                .await["edges"],
            json!([edge])
        );
        assert_eq!(
            f.owner("GET", "/activity?all_projects=true", Value::Null)
                .await,
            activity
        );
    }
}

#[tokio::test]
async fn mixed_focus_ids_never_mix_scopes_or_send_ineligible_memories() {
    let mut f = Fixture::new().await;
    let mut provider = Provider::completion(skip()).await;
    provider.configure(&mut f, true, 100).await;
    let a = capture_pair(&f, "EastQuartz").await;
    let b = capture_pair(&f, "WestQuartz").await;
    let pref = f
        .post_capture(
            &f.owner,
            &uuid(),
            json!({"memories":[
                {"kind":"preference","title":"Formatting","content":"Prefer compact Quartz tables."}
            ]}),
            200,
        )
        .await;
    let private = f.create("NeverSendQuartz", "normal").await;
    let pinned = f.send("POST", "/memories", &f.owner, json!({
        "title":"PinnedQuartz","content":"Pinned Quartz journal","importance":"pinned","project_id":a["project_id"]
    }), &[("idempotency-key", &uuid())], 200).await.1;
    let hints = json!([
        a["ids"][0],
        b["ids"][0],
        pref["ids"][0],
        private,
        pinned["id"]
    ]);
    f.post_capture(
        &f.owner,
        &uuid(),
        json!({"memories":[],"focus_ids":hints}),
        200,
    )
    .await;
    control(&f, "run").await;
    let result = run_until(&f, |s| {
        s["last_error"].is_string() || (s["pending"] == 0 && s["state"] == "idle")
    })
    .await;
    assert_eq!(result["last_error"], Value::Null, "{result}");
    let mut seen = Vec::new();
    while !provider.requests.is_empty() {
        let review = provider.request(&f);
        let wire = review.to_string();
        for forbidden in [
            "NeverSendQuartz",
            "PinnedQuartz",
            &private,
            pinned["id"].as_str().unwrap(),
        ] {
            assert!(!wire.contains(forbidden));
        }
        for (scope, marker) in [
            (&a, "EastQuartz"),
            (&b, "WestQuartz"),
            (&pref, "compact Quartz"),
        ] {
            let ids = scope["ids"].as_array().unwrap();
            if ids.contains(&review["anchor"]) {
                assert!(wire.contains(marker));
                for m in review["memories"].as_array().unwrap() {
                    assert!(ids.contains(&m["id"]));
                    seen.push(m["id"].clone());
                }
            } else {
                assert!(!wire.contains(marker));
                for id in ids {
                    assert!(!wire.contains(id.as_str().unwrap()));
                }
            }
        }
    }
    for id in [
        &a["ids"][0],
        &a["ids"][1],
        &b["ids"][0],
        &b["ids"][1],
        &pref["ids"][0],
    ] {
        assert!(seen.contains(id));
    }
}

async fn failed_pass(f: &mut Fixture, provider: &mut Provider, daily_limit: u32) -> (Value, Value) {
    provider.configure(f, true, daily_limit).await;
    let before = f.owner("GET", "/admin/export", Value::Null).await;
    control(f, "run").await;
    let result = run_until(f, |s| {
        s["state"] != "running" && s["last_error"].is_string()
    })
    .await;
    assert_eq!(result["requests_today"], 1);
    assert_eq!(result["pending"], 2);
    assert!(result["last_success_at"].is_null());
    assert_eq!(result["links_created"], 0);
    assert_eq!(f.owner("GET", "/admin/export", Value::Null).await, before);
    let review = provider.request(f);
    assert_eq!(review["memories"].as_array().unwrap().len(), 2);
    assert!(provider.requests.is_empty());
    let activity = f
        .owner("GET", "/activity?all_projects=true", Value::Null)
        .await;
    for value in [&result, &activity] {
        let wire = value.to_string();
        for secret in [CANARY, API_KEY, "Quartz journal", &provider.url] {
            assert!(!wire.contains(secret));
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM maintenance_locks WHERE review_id IS NOT NULL"
        )
        .fetch_one(f.app.service.pool())
        .await
        .unwrap(),
        0
    );
    (result, review)
}

#[tokio::test]
async fn manual_link_conflict_does_not_block_another_project_or_a_probe() {
    let mut f = Fixture::new().await;
    let first = capture_pair(&f, "Protected").await;
    let ids = &first["ids"];
    let edge = json!({"source":ids[0],"target":ids[1],"relation":"references"});
    f.owner("POST", "/relations", edge.clone()).await;
    let mut unlink = edge.clone();
    unlink["action"] = json!("unlink");
    unlink["reason"] = json!(CANARY);
    let proposal = json!({"actions":[unlink]});
    let response = Provider::message(proposal.to_string());
    let source = ids[0].as_str().unwrap().to_owned();
    let mut provider = Provider::respond_with(StatusCode::OK, move |body| {
        if body.to_string().contains(&source) {
            response.clone()
        } else {
            Provider::message(skip())
        }
    })
    .await;

    // Both endpoints are leased, but undoing this owner decision is a local
    // 409. It must leave the edge intact and defer only this cluster.
    let (state, review) = failed_pass(&mut f, &mut provider, 100).await;
    assert_eq!(review["relations"], json!([edge]));
    assert_eq!(state["last_error"], "proposal_rejected");
    assert_eq!(state["last_error_detail"], "protected_change");
    assert_eq!(state["state"], "idle", "{state}");
    let second = capture_pair(&f, "Independent").await;
    // Advance only the second project's capture delay. The global run
    // control would also make the rejected cluster ready again.
    sqlx::query("UPDATE background_jobs SET due_at=unixepoch() WHERE project_id=?")
        .bind(second["project_id"].as_str().unwrap())
        .execute(f.app.service.pool())
        .await
        .unwrap();
    let done = run_until(&f, |s| s["requests_today"] == 2 && s["state"] != "running").await;
    assert_eq!(done["pending"], 2);
    assert!(done["last_success_at"].is_string());
    assert!(done["last_error_detail"].is_null());
    let next = provider.request(&f);
    assert!(second["ids"].as_array().unwrap().contains(&next["anchor"]));
    control(&f, "test").await;
    assert_eq!(provider.request(&f)["synthetic"], true);
    assert_eq!(status(&f).await["requests_today"], 3);
    assert!(provider.requests.is_empty());

    // The public API only exposes a sanitized error. Retry the same proposal
    // on a fresh lease to verify the exact conflict at the service boundary.
    control(&f, "run").await;
    let service = &f.app.service;
    let retry = service.maintenance_next(10_000).await.unwrap().unwrap();
    assert_eq!(retry["relations"], json!([edge]));
    let lease = retry["review_id"].as_str().unwrap();
    let error = service
        .maintenance_finish(lease, proposal)
        .await
        .unwrap_err();
    assert_eq!(error.status, 409);
    service.maintenance_defer(lease, 30).await.unwrap();
}

#[tokio::test]
async fn provider_outage_and_throttling_keep_work_pending_without_echoing_errors() {
    for (code, expected) in [
        (StatusCode::TOO_MANY_REQUESTS, "provider_rate_limited"),
        (StatusCode::SERVICE_UNAVAILABLE, "provider_unavailable"),
        (StatusCode::UNAUTHORIZED, "provider_authentication_failed"),
    ] {
        let mut f = Fixture::new().await;
        let pair = capture_pair(&f, "Retry").await;
        let mut provider = Provider::start(
            code,
            json!({"error":{"message":
            format!("Bearer {API_KEY} {CANARY} Quartz journal")}}),
        )
        .await;
        let (state, _) = failed_pass(&mut f, &mut provider, 100).await;
        assert_eq!(state["last_error"], expected);
        assert!(state["next_run_at"].as_str().unwrap().ends_with('Z'));
        if code == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(state["state"], "rate_limited");
        }
        f.restart().await;
        let persisted = status(&f).await;
        assert_eq!(persisted["last_error"], state["last_error"]);
        assert_eq!(persisted["requests_today"], 1);
        searchable(&f, &pair).await;
        capture_pair(&f, "DuringOutage").await;
    }
}

#[tokio::test]
async fn overflow_limits_only_the_failed_anchor_until_its_revision_changes() {
    let mut f = Fixture::new().await;
    capture_pair(&f, "Overflow").await;
    let mut provider = Provider::start(
        StatusCode::BAD_REQUEST,
        json!({"error":{"code":"context_length_exceeded","message":CANARY}}),
    )
    .await;
    let (state, review) = failed_pass(&mut f, &mut provider, 1).await;
    assert_eq!(state["last_error"], "context_length_exceeded");
    f.restart().await;
    // The limit follows the anchor, not every record in the failed request.
    let limits: Vec<(String, i64)> =
        sqlx::query_as("SELECT memory_id,input_cap FROM maintenance_input_limits")
            .fetch_all(f.app.service.pool())
            .await
            .unwrap();
    let anchor = review["anchor"].as_str().unwrap();
    assert_eq!(limits.len(), 1);
    assert_eq!(limits[0].0, anchor);
    assert!((1..(128_000 - 8192)).contains(&limits[0].1));
    let after = status(&f).await;
    assert_eq!(after["context_window"], 128_000);
    assert_eq!(after["state"], "rate_limited");
    f.send(
        "PATCH",
        &format!("/memories/{anchor}"),
        &f.owner,
        json!({"content":"A shorter journal entry."}),
        &[("if-match", "\"1\"")],
        200,
    )
    .await;
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM maintenance_input_limits")
        .fetch_one(f.app.service.pool())
        .await
        .unwrap();
    assert_eq!(remaining, 0);
    assert!(provider.requests.is_empty());
}

#[tokio::test]
async fn rejection_details_survive_restart_without_exposing_provider_text() {
    for (action, relation, detail) in [
        ("link", CANARY, "invalid_change"),
        ("unlink", "references", "change_conflict"),
    ] {
        let mut f = Fixture::new().await;
        let pair = capture_pair(&f, "Rejected").await;
        let ids = &pair["ids"];
        let proposal = json!({"actions":[{"action":action,"source":ids[0],"target":ids[1],
            "relation":relation,"reason":CANARY}]});
        let mut provider = Provider::completion(proposal.to_string()).await;
        let (result, _) = failed_pass(&mut f, &mut provider, 100).await;
        f.restart().await;
        for state in [result, status(&f).await] {
            assert_eq!(state["last_error"], "proposal_rejected");
            assert_eq!(state["last_error_detail"], detail);
        }
    }
}

#[tokio::test]
async fn untrusted_completions_cannot_override_a_lease_or_partially_apply() {
    for case in ["outside", "duplicate", "secret", "extra", "trailing"] {
        let mut f = Fixture::new().await;
        let pair = capture_pair(&f, "Safety").await;
        let ids = &pair["ids"];
        let valid = json!({"action":"link","source":ids[0],"target":ids[1],
            "relation":"references","reason":"Related journal notes"});
        let content = match case {
            "outside" => {
                let outside = f.create("Protected", "pinned").await;
                json!({"actions":[valid,{"action":"archive","source":outside,"reason":CANARY}]})
                    .to_string()
            }
            "duplicate" => json!({"actions":[valid,valid]}).to_string(),
            "secret" => json!({"actions":[valid,{"action":"update","source":ids[0],
                "content":format!("DB_PASSWORD={CANARY}"),"reason":"Use new setting"}]})
            .to_string(),
            "extra" => json!({"actions":[valid],"review_id":uuid(),"actor":CANARY}).to_string(),
            "trailing" => format!("{} {CANARY}", json!({"actions":[valid]})),
            _ => unreachable!(),
        };
        let mut provider = Provider::completion(content).await;
        let (result, _) = failed_pass(&mut f, &mut provider, 100).await;
        let (expected, detail) = match case {
            "outside" => ("proposal_rejected", "outside_review"),
            "duplicate" => ("proposal_rejected", "conflicting_actions"),
            "secret" => ("proposal_rejected", "unsafe_content"),
            "extra" => ("invalid_provider_response", "invalid_actions"),
            "trailing" => ("invalid_provider_response", "invalid_json"),
            _ => unreachable!(),
        };
        assert_eq!(result["last_error"], expected, "{case}");
        assert_eq!(result["last_error_detail"], detail, "{case}");
        searchable(&f, &pair).await;
    }
}

#[tokio::test]
async fn restoring_ready_work_preserves_spent_quota_and_requires_owner_resume() {
    let mut f = Fixture::new().await;
    let mut provider = Provider::completion(skip()).await;
    provider.configure(&mut f, true, 1).await;
    let pair = capture_pair(&f, "Restored").await;
    control(&f, "run").await;
    let snapshot = f.backup().await;

    let spent = run_until(&f, |s| s["state"] == "rate_limited" && s["pending"] == 0).await;
    assert_eq!(spent["requests_today"], 1);
    assert_eq!(spent["input_tokens"], 357);
    assert_eq!(spent["output_tokens"], 48);
    provider.request(&f);

    f.app.service.pool().close().await;
    restore(f.home.path(), &snapshot).await.unwrap();
    f.restart().await;
    let restored = status(&f).await;
    assert_eq!(restored["state"], "paused");
    assert_eq!(restored["paused"], true);
    assert_eq!(restored["pending"], 2);
    assert!(restored["next_run_at"].is_null());
    for key in [
        "requests_today",
        "input_tokens",
        "output_tokens",
        "peak_context_tokens",
    ] {
        assert_eq!(restored[key], spent[key], "{key}");
    }
    let run = format!("{ADMIN}/run");
    f.send("POST", &run, &f.owner, json!({}), &[], 409).await;
    // The application lease gate runs independently of the server quota.
    assert!(
        f.app
            .service
            .maintenance_next(10000)
            .await
            .unwrap()
            .is_none()
    );
    control(&f, "resume").await;
    assert_eq!(status(&f).await["state"], "rate_limited");
    f.send("POST", &run, &f.owner, json!({}), &[], 429).await;
    assert!(provider.requests.is_empty());

    // Grant one more request in this fixture to demonstrate the restored
    // jobs were ready all along. No new capture or reorganization is needed.
    provider.configure(&mut f, true, 2).await;
    let done = run_until(&f, |s| s["pending"] == 0 && s["state"] == "rate_limited").await;
    assert_eq!(done["requests_today"], 2);
    let review = provider.request(&f);
    assert!(pair["ids"].as_array().unwrap().contains(&review["anchor"]));
    assert!(provider.requests.is_empty());
}

#[tokio::test]
async fn v4_upgrade_queues_only_active_unpinned_project_memories_and_shared_preferences() {
    use sqlx::{
        Connection, SqlSafeStr, SqliteConnection,
        migrate::{Migration, MigrationType, Migrator},
        sqlite::SqliteConnectOptions,
    };
    let home = private_home();
    let _lock = lock(home.path()).unwrap();
    let mut old = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(home.path().join("data/anki.db"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    let history = [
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
    ]
    .into_iter()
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
        INSERT INTO projects VALUES('p','Legacy','2024-01-01','owner');
        WITH legacy(id,project_id,kind,importance,status) AS (VALUES
            ('project','p','note','high','active'),
            ('preference',NULL,'preference','normal','active'),
            ('shared',NULL,'note','normal','active'),
            ('pinned','p','fact','pinned','active'),
            ('pinned-pref',NULL,'preference','pinned','active'),
            ('expired','p','note','normal','archived'),
            ('old-pref',NULL,'preference','normal','archived'),
            ('superseded','p','note','normal','superseded')
        )
        INSERT INTO memories(id,title,summary,content,kind,project_id,tags,"references",
            importance,status,revision,created_at,created_by,updated_at,updated_by)
        SELECT id,id,'','Legacy '||id,kind,project_id,'[]','[]',importance,status,1,
            '2024-01-01','owner','2024-01-01','owner' FROM legacy;
        INSERT INTO relations VALUES('project','superseded','supersedes');
        INSERT INTO memory_revisions SELECT id,revision,json_object(
            'id',id,'title',title,'summary',summary,'content',content,'kind',kind,'project_id',project_id,
            'tags',json(tags),'references',json("references"),'importance',importance,'status',status,
            'revision',revision,'created_at',created_at,'created_by',created_by,
            'updated_at',updated_at,'updated_by',updated_by) FROM memories;
    "#).execute(&mut old).await.unwrap();
    old.close().await.unwrap();

    // Inspect immediately after migration, before any scheduled discovery.
    let app = open(home.path(), "127.0.0.1:7391".parse().unwrap())
        .await
        .unwrap();
    let jobs: Vec<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT memory_id,project_id,pending_at IS NOT NULL AND due_at<=unixepoch()
         FROM background_jobs ORDER BY memory_id",
    )
    .fetch_all(app.service.pool())
    .await
    .unwrap();
    assert_eq!(
        jobs,
        vec![
            ("preference".into(), None, true),
            ("project".into(), Some("p".into()), true),
        ]
    );
    app.service.pool().close().await;
}

#[tokio::test]
async fn focused_correction_reaches_provider_with_old_and_new_reference_evidence() {
    let mut f = Fixture::new().await;
    let old_refs = json!([{"path":"legacy.rs","branch":"release","symbol":"start","commit":"abc","hash":"123"}]);
    let new_refs =
        json!([{"path":"src/main.rs","branch":"main","symbol":"boot","commit":"def","hash":"456"}]);
    let old = f
        .post_capture(
            &f.owner,
            &uuid(),
            json!({
                "project_name":"Example","memories":[{"title":"Startup","kind":"fact",
                "content":"Launch via Make.","references":old_refs}]
            }),
            200,
        )
        .await;
    let previous = &old["ids"][0];
    // The old ticket is already due. New writes normally wait 30 seconds.
    f.app.service.maintenance_control("run").await.unwrap();
    let correction = f
        .post_capture(
            &f.owner,
            &uuid(),
            json!({
                "project_id":old["project_id"],"focus_ids":[previous,"unknown"],
                "memories":[{"title":"Development","kind":"fact",
                "content":"Cargo runs the application.","references":new_refs}]
            }),
            200,
        )
        .await;
    let current = &correction["ids"][0];
    let times: Vec<i64> = sqlx::query_scalar("SELECT due_at FROM background_jobs")
        .fetch_all(f.app.service.pool())
        .await
        .unwrap();
    assert_eq!(times.len(), 2);
    assert_eq!(times[0], times[1]);
    let mut provider = Provider::completion(
        json!({"actions":[{
            "action":"link","source":current,"target":previous,
            "relation":"related_to","reason":"Branch-specific launch instructions"
        }]})
        .to_string(),
    )
    .await;
    provider.configure(&mut f, true, 1).await;
    control(&f, "run").await;
    let state = run_until(&f, |s| s["last_error"].is_string() || s["pending"] == 0).await;
    assert_eq!(state["last_error"], Value::Null);
    assert_eq!(state["links_created"], 1);
    let review = provider.request(&f);
    let notes = review["memories"].as_array().unwrap();
    assert_eq!(notes.len(), 2);
    for (id, refs) in [(previous, old_refs), (current, new_refs)] {
        let note = notes.iter().find(|m| m["id"] == *id).unwrap();
        assert_eq!(note["references"], refs);
        assert!(note.get("checkout").is_none());
        let stored = f
            .owner(
                "GET",
                &format!("/memories/{}", id.as_str().unwrap()),
                Value::Null,
            )
            .await;
        assert_eq!(stored["status"], "active");
        assert_eq!(stored["revision"], 1);
    }
    assert!(!review.to_string().contains("unknown"));
}
