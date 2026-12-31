use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, Method, StatusCode, Uri},
};
use rmcp::handler::server::wrapper::Parameters;
use std::{
    fs,
    sync::{Arc, Mutex},
};
use tempfile::TempDir;
use tokio::sync::mpsc;

type Request = (Method, Uri, HeaderMap, Value);

async fn fixture(
    responses: Vec<(StatusCode, Value)>,
) -> (TempDir, Anki, mpsc::UnboundedReceiver<Request>) {
    fixture_mode(responses, "[automation]\nmode='capture'").await
}

async fn fixture_mode(
    responses: Vec<(StatusCode, Value)>,
    config: &str,
) -> (TempDir, Anki, mpsc::UnboundedReceiver<Request>) {
    let dir = tempfile::tempdir().unwrap();
    if !config.is_empty() {
        fs::write(dir.path().join("config.toml"), config).unwrap();
    }
    let cwd = dir.path().join("Demo").join("src");
    fs::create_dir_all(&cwd).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = anki_client_core::Client::connect(
        &format!("http://{}", listener.local_addr().unwrap()),
        "fixture",
    )
    .unwrap();
    let server = Anki::new(client, dir.path().into(), cwd).unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    let responses = Arc::new(Mutex::new(responses.into_iter()));
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, body: axum::body::Bytes| {
            let body: Value = serde_json::from_slice(&body).unwrap_or_default();
            tx.send((method, uri, headers, body.clone())).unwrap();
            let (status, response) = responses
                .lock()
                .unwrap()
                .next()
                .expect("unexpected request");
            async move { (status, Json(response)) }
        },
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (dir, server, rx)
}

fn git_repo(root: &std::path::Path) {
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
}

fn fact(kind: &str) -> Value {
    json!({"kind":kind,"title":"Style","content":"Use sentence case for button labels."})
}

fn batch(memories: Value, id: Uuid) -> Capture {
    let mut args = json!({"memories":memories,"review_id":id});
    if memories == json!([]) {
        args["skip_reason"] = json!("no_durable_facts");
    }
    serde_json::from_value(args).unwrap()
}

fn begin(server: &Anki, turn: &str) -> Uuid {
    capture::begin(&server.home, "codex", "session", Some(turn), &server.cwd).unwrap()
}

fn reminder(server: &Anki, turn: &str) -> Option<Uuid> {
    capture::request_review(&server.home, "codex", "session", Some(turn)).unwrap()
}

const UNAVAILABLE: &str = "Capture unavailable or invalid. Continue the task.";

async fn capture_error(server: &Anki, args: Capture) -> String {
    let reply = server.anki_capture(Parameters(Automatic(args))).await;
    assert_eq!(reply.is_error, Some(true));
    let reply = serde_json::to_value(reply).unwrap();
    assert!(!reply.to_string().contains("fixture_value"));
    reply["content"][0]["text"].as_str().unwrap().to_owned()
}

#[test]
fn rejects_malformed_inputs_and_scope_overrides() {
    for invalid in [
        json!({}),
        json!({"memories":null}),
        json!({"memories":"[]"}),
        json!({"memories":[],"review_id":null}),
        json!({"memories":[],"review_id":"bad"}),
        json!({"memories":[],"project_id":"p"}),
        json!({"memories":[],"project_name":"p"}),
        json!({"memories":[],"idempotency_key":Uuid::new_v4()}),
        json!({"memories":[fact("bogus")]}),
        json!({"memories":[{"title":"t","kind":"decision","content":"c","references":[["a"]]}]}),
        json!({"memories":[{"title":"t","kind":"decision","content":"c","references":[{"path":"p","hash":null}]}]}),
        json!({"memories":[{"title":"t","kind":"decision","content":"c","importance":"pinned"}]}),
        json!({"memories":[{"title":"t","kind":"decision","content":"c","importance":{"high":null}}]}),
        json!({"memories":[],"skip_reason":"already_known","focus_ids":null}),
        json!({"memories":[["decision","t","c"]]}),
        json!({"memories":[{"title":"t","kind":"fix"}]}),
        json!({"memories":[{"title":"t","content":"c","kind":"decision","tags":null}]}),
        json!({"memories":[{"title":"t","content":"c","kind":{"decision":null}}]}),
    ] {
        assert!(
            serde_json::from_value::<crate::input::Automatic<Capture>>(invalid.clone()).is_err(),
            "{invalid}"
        );
    }
}

#[tokio::test]
async fn validation_and_empty_reviews_are_local_and_scoped() {
    let (_dir, server, mut rx) = fixture(vec![]).await;
    let previous = begin(&server, "old");
    let id = begin(&server, "current");
    let other = capture::begin(&server.home, "claude", "different", None, &server.home).unwrap();
    for invalid in [Uuid::new_v4(), previous, other] {
        for memories in [json!([]), json!([fact("preference")])] {
            assert!(server.capture(batch(memories, invalid)).await.is_err());
        }
    }
    for (field, text, guidance) in [
        ("title", " ".into(), "120"),
        ("content", " ".into(), "800"),
        ("title", "a".repeat(121), "120"),
        ("title", "字".repeat(86), "256"),
        ("content", "a".repeat(801), "800"),
        ("title", "token=fixture_value".into(), "non-sensitive"),
        (
            "content",
            "User: fixture_value\nAssistant: hi".into(),
            "non-sensitive",
        ),
        ("content", "tool output: fixture_value".into(), "concise"),
    ] {
        let mut bad = fact("preference");
        bad[field] = Value::String(text);
        let error = capture_error(&server, batch(json!([fact("preference"), bad]), id)).await;
        assert!(error.contains(&format!("memories[1].{field}")), "{error}");
        assert!(error.contains(guidance), "{error}");
    }
    let unscoped = json!([fact("fix"), fact("preference")]);
    assert_eq!(
        capture_error(&server, batch(unscoped, id)).await,
        UNAVAILABLE
    );
    assert_eq!(reminder(&server, "current"), Some(id));
    let next = begin(&server, "next");
    let empty = json!({"saved":0,"duplicates":0,"ids":[],"project_id":null});
    assert_eq!(server.capture(batch(json!([]), next)).await.unwrap(), empty);
    assert_eq!(reminder(&server, "next"), None);
    assert_eq!(server.capture(batch(json!([]), next)).await.unwrap(), empty);
    assert!(
        server
            .capture(batch(json!([fact("preference")]), next))
            .await
            .is_err()
    );
    assert_eq!(
        server
            .capture(
                serde_json::from_value(json!({"memories":[],"skip_reason":"no_durable_facts"}))
                    .unwrap()
            )
            .await
            .unwrap(),
        empty
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn scope_follows_current_link_for_search_and_capture() {
    let hits = json!({"results":[]});
    let git = json!({"saved":1,"duplicates":1,"ids":["mem_f"],"project_id":"prj_git"});
    let linked = json!({"saved":1,"duplicates":0,"ids":["mem_d"],"project_id":"prj_link"});
    let (_dir, server, mut rx) = fixture(
        vec![hits.clone(), git, hits, linked]
            .into_iter()
            .map(|v| (StatusCode::OK, v))
            .collect(),
    )
    .await;
    let root = server.cwd.parent().unwrap();
    git_repo(root);
    let query = || Parameters(serde_json::from_value(json!({"query":"style"})).unwrap());
    assert_ne!(server.anki_search(query()).await.is_error, Some(true));
    let (method, uri, _, body) = rx.try_recv().unwrap();
    assert_eq!(method, Method::POST);
    assert_eq!(uri.path(), "/api/1.0/search");
    assert_eq!(body["project_name"], "Demo");
    assert_eq!(body["include_references"], true);
    assert_eq!(body["budget"], 4000);
    assert!(body.get("project").is_none());
    let id = begin(&server, "git");
    let mixed = json!([fact("fix"), fact("preference")]);
    let reply = server.capture(batch(mixed.clone(), id)).await.unwrap();
    assert_eq!(reply["duplicates"], 1);
    let (_, _, headers, body) = rx.try_recv().unwrap();
    assert_eq!(headers["idempotency-key"], id.to_string());
    assert_eq!(body, json!({"memories":mixed,"project_name":"Demo"}));
    assert_eq!(reminder(&server, "git"), None);

    fs::write(root.join(".anki.toml"), "[project]\nid='prj_link'").unwrap();
    assert!(server.capture(batch(mixed, id)).await.is_err());
    assert_ne!(server.anki_search(query()).await.is_error, Some(true));
    let body = rx.try_recv().unwrap().3;
    assert_eq!(body["project"], "prj_link");
    assert_eq!(body["include_references"], true);
    assert!(body.get("project_name").is_none());
    let decisions = json!([fact("decision")]);
    server
        .capture(batch(decisions.clone(), begin(&server, "linked")))
        .await
        .unwrap();
    assert_eq!(
        rx.try_recv().unwrap().3,
        json!({"memories":decisions,"project_id":"prj_link"})
    );

    let pending = begin(&server, "disabled");
    fs::write(server.home.join("config.toml"), "[capture]\nenabled=false").unwrap();
    assert!(server.capture(batch(decisions, pending)).await.is_err());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn inferred_git_name_omits_explicit_all_projects_false() {
    let (_dir, server, mut rx) = fixture(vec![(StatusCode::OK, json!({"results":[]}))]).await;
    git_repo(server.cwd.parent().unwrap());
    let args = serde_json::from_value(json!({"query":"style","all_projects":false})).unwrap();
    assert_ne!(
        server.anki_search(Parameters(args)).await.is_error,
        Some(true)
    );
    let (_, uri, _, body) = rx.try_recv().unwrap();
    assert_eq!(uri.path(), "/api/1.0/search");
    assert_eq!(body["project_name"], "Demo");
    assert_eq!(body["include_references"], true);
    assert!(body.get("all_projects").is_none());
    assert!(body.get("project").is_none());
}

#[tokio::test]
async fn git_name_is_only_used_for_implicit_search_with_capture_enabled() {
    let (_dir, server, mut rx) = fixture(vec![(StatusCode::OK, json!({"results":[]})); 3]).await;
    git_repo(&server.cwd);
    for args in [
        json!({"query":"style","project":"other"}),
        json!({"query":"style","all_projects":true}),
        json!({"query":"style"}),
    ] {
        if args.get("project").is_none() && args.get("all_projects").is_none() {
            fs::write(server.home.join("config.toml"), "[capture]\nenabled=false").unwrap();
        }
        let params = Parameters(serde_json::from_value(args.clone()).unwrap());
        assert_ne!(server.anki_search(params).await.is_error, Some(true));
        let (_, uri, _, body) = rx.try_recv().unwrap();
        assert_eq!(uri.path(), "/api/1.0/search");
        assert!(body.get("project_name").is_none());
        assert!(body.get("include_references").is_none());
        assert_eq!(body["project"], args["project"]);
        assert_eq!(body["all_projects"], args["all_projects"]);
    }
}

#[tokio::test]
async fn only_default_scoped_reads_can_annotate_and_legacy_servers_keep_the_scope() {
    let response = (
        StatusCode::OK,
        json!({"results":[{
            "id":"a","revision":1,"title":"Style","snippet":"Buttons",
            "references":[{"path":"private.txt"}],"checkout":"untrusted"
        }]}),
    );
    let legacy = (
        StatusCode::BAD_REQUEST,
        json!({"error":{
            "code":"invalid_request","message":"Unexpected input field"
        }}),
    );
    let (_dir, server, mut rx) = fixture(vec![
        response.clone(),
        response.clone(),
        response.clone(),
        response.clone(),
        legacy,
        response.clone(),
        response,
    ])
    .await;
    for (i, args) in [
        json!({"query":"style"}),
        json!({"query":"style","project":"other"}),
        json!({"query":"style","project":"here"}),
        json!({"query":"style","all_projects":true}),
        json!({"query":"style","tag":"rust","budget":128}),
        json!({"query":"style"}),
    ]
    .into_iter()
    .enumerate()
    {
        if i == 1 {
            fs::write(server.cwd.join(".anki.toml"), "[project]\nid='here'").unwrap();
        }
        if i == 5 {
            fs::write(server.home.join("config.toml"), "[automation]\nmode='off'").unwrap();
        }
        let reply = server
            .anki_search(Parameters(serde_json::from_value(args).unwrap()))
            .await;
        assert_ne!(reply.is_error, Some(true));
        let text = serde_json::to_string(&reply).unwrap();
        assert!(text.contains("Buttons"));
        assert!(!text.contains("private.txt") && !text.contains("untrusted"));
        assert_eq!(text.contains("checkout"), i == 5);
        let (_, uri, _, mut body) = rx.try_recv().unwrap();
        assert_eq!(uri.path(), "/api/1.0/search");
        if i == 4 {
            assert_eq!(body["budget"], 2128);
            assert_eq!(
                body.as_object_mut().unwrap().remove("include_references"),
                Some(json!(true))
            );
            assert_eq!(body["project"], "here");
            let (_, uri, _, retry) = rx.try_recv().unwrap();
            assert_eq!(uri.path(), "/api/1.0/search");
            body["budget"] = json!(128);
            assert_eq!(retry, body);
        } else if i == 5 {
            assert_eq!(body["project"], "here");
            assert_eq!(body["include_references"], true);
        } else {
            assert_eq!(body["budget"], 2000);
            assert!(body.get("include_references").is_none());
        }
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn remote_git_metadata_requires_explicit_opt_in_even_after_config_changes() {
    let (_dir, mut server, _) = fixture(vec![]).await;
    server.client = anki_client_core::Client::connect("https://remote.invalid", "fixture").unwrap();
    assert!(!server.identifiers_allowed());
    git_repo(server.cwd.parent().unwrap());
    let query = serde_json::from_value(json!({"query":"style"})).unwrap();
    assert_eq!(
        server.search_body(query).unwrap(),
        json!({
            "query":"style","project_name":"Demo","include_references":true
        })
    );
    let memories = json!([fact("fact")]);
    let args = serde_json::from_value(json!({"memories":memories})).unwrap();
    assert_eq!(
        server.prepare_capture(&args, &[], false).unwrap(),
        json!({"memories":memories,"project_name":"Demo"})
    );
    assert!(server.prepare_capture(&args, &[], true).is_err());
    let config = server.home.join("config.toml");
    fs::write(&config, "[hooks]\nremote_identifiers=true").unwrap();
    assert!(server.identifiers_allowed());
    assert!(server.prepare_capture(&args, &[], true).is_ok());
    fs::write(&config, "[hooks]\nremote_identifiers=false").unwrap();
    assert!(!server.identifiers_allowed());
}

#[tokio::test]
#[cfg(unix)]
async fn supplied_reference_is_frozen_for_retries_and_checked_on_search() {
    let receipt = json!({"saved":1,"duplicates":1,"ids":[B],"project_id":"linked"});
    let hit = json!({"budget":{"requested":328,"used":310,"estimated":true},"results":[{
        "id":A,"revision":3,"title":"Style","snippet":format!("{}Style guide", "Buttons".repeat(90)),
        "references":[{"path":"style.txt","symbol":"retired_symbol"}]
    }]});
    let pair = json!({"results":[hit["results"][0], {
        "id":B,"revision":1,"title":"Style".repeat(14),"snippet":"Other buttons"
    }]});
    let (_dir, server, mut rx) = fixture(vec![
        (
            StatusCode::BAD_REQUEST,
            json!({"error":{"code":"invalid_request","message":"Bad reference: /private/fixture_value"}}),
        ),
        supports_hints(),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error":{"code":"busy","message":"Retry"}}),
        ),
        (StatusCode::OK, receipt.clone()),
        supports_hints(),
        (StatusCode::OK, receipt.clone()),
        (StatusCode::OK, hit),
        (StatusCode::OK, pair.clone()),
        (StatusCode::OK, pair),
    ])
    .await;
    let root = server.cwd.parent().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &server.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(root.join(".anki.toml"), "[project]\nid='linked'").unwrap();
    let file = root.join("style.txt");
    fs::write(&file, "private file contents").unwrap();
    git(&["add", "style.txt"]);
    git(&["commit", "-qm", "test: create fixture"]);
    let mut full: Capture =
        serde_json::from_value(json!({"memories":vec![fact("fact");4]})).unwrap();
    for (index, memory) in full.memories.iter_mut().enumerate() {
        memory.references = Some(
            (0..4)
                .map(|pos| {
                    serde_json::from_value(
                        json!({"path":"style.txt","symbol":format!("item_{index}_{pos}")}),
                    )
                    .unwrap()
                })
                .collect(),
        );
    }
    let mut remote = server.clone();
    remote.client = anki_client_core::Client::connect("https://remote.invalid", "fixture").unwrap();
    assert!(!remote.enrich_references(&mut full, &[]).unwrap());
    assert!(server.enrich_references(&mut full, &[]).unwrap());
    for (index, memory) in full.memories.iter().enumerate() {
        for (pos, reference) in memory.references.as_ref().unwrap().iter().enumerate() {
            assert_eq!(reference.symbol, Some(format!("item_{index}_{pos}")));
            assert!(reference.hash.is_some() && reference.commit.is_some());
        }
    }
    let mut memories = json!([fact("fact"), fact("preference")]);
    memories[0]["references"] = json!([{"path":"style.txt"}]);
    let rejected = batch(memories.clone(), begin(&server, "rejected"));
    assert_eq!(capture_error(&server, rejected).await, UNAVAILABLE);
    let body = rx.try_recv().unwrap().3;
    assert!(body["memories"][0]["references"][0]["hash"].is_string());

    let id = begin(&server, "verified");
    let mut args = batch(memories.clone(), id);
    args.focus_ids = Some(vec![A.into()]);
    let (result, original) = tokio::join!(
        server.capture(args),
        timeout(Duration::from_secs(5), async {
            assert_eq!(rx.recv().await.unwrap().1.path(), "/api/1.0/status");
            let (_, uri, headers, body) = rx.recv().await.unwrap();
            assert_eq!(uri.path(), "/api/1.0/capture");
            assert_eq!(headers["idempotency-key"], id.to_string());
            assert_eq!(body["focus_ids"], json!([A]));
            assert_eq!(body["memories"][1], memories[1]);
            let reference = &body["memories"][0]["references"][0];
            assert_eq!(reference["path"], "style.txt");
            assert_eq!(reference["branch"], "main");
            assert!(reference["commit"].is_string() && reference["hash"].is_string());
            assert!(!body.to_string().contains("private file contents"));
            fs::write(&file, "different contents").unwrap();
            let (_, _, retry_headers, retry_body) = rx.recv().await.unwrap();
            assert_eq!(retry_headers["idempotency-key"], id.to_string());
            assert_eq!(retry_body, body);
            body
        })
    );
    assert_eq!(result.unwrap(), receipt);
    let original = original.unwrap();
    assert_eq!(reminder(&server, "verified"), None);
    let restarted = Anki::new(
        server.client.clone(),
        server.home.clone(),
        server.cwd.clone(),
    )
    .unwrap();
    memories[0]["title"] = json!(" Style ");
    let mut replay = batch(memories.clone(), id);
    replay.focus_ids = Some(vec![A.into(), A.into()]);
    assert_eq!(restarted.capture(replay).await.unwrap(), receipt);
    expect_status(&mut rx);
    let (_, uri, headers, replayed) = rx.try_recv().unwrap();
    assert_eq!(uri.path(), "/api/1.0/capture");
    assert_eq!(headers["idempotency-key"], id.to_string());
    assert_eq!(replayed, original);
    // Even manually supplying the exact generated fields changes the input.
    let mut changed = batch(original["memories"].clone(), id);
    changed.focus_ids = Some(vec![A.into()]);
    assert!(restarted.capture(changed).await.is_err());
    let mut changed = batch(memories, id);
    changed.focus_ids = Some(vec![B.into()]);
    assert!(restarted.capture(changed).await.is_err());
    assert!(rx.try_recv().is_err());
    let args = serde_json::from_value(json!({"query":"style","limit":1,"budget":128})).unwrap();
    let reply = server.anki_search(Parameters(args)).await;
    let reply = serde_json::to_value(reply).unwrap();
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(text.len() <= 384);
    let page: Value = serde_json::from_str(text).unwrap();
    assert_eq!(page["budget"]["requested"], 128);
    assert_eq!(page["budget"]["used"], text.len().div_ceil(3));
    assert_eq!(page["truncated"], true);
    assert_eq!(page["has_more"], false);
    assert!(
        page["results"][0]["snippet"]
            .as_str()
            .unwrap()
            .ends_with("Style guide")
    );
    assert!(text.contains("symbol_missing") && text.contains(A));
    assert!(!text.contains("style.txt") && !text.contains("retired_symbol"));
    let body = rx.try_recv().unwrap().3;
    assert_eq!(
        body,
        json!({"query":"style","limit":1,"budget":328,"semantic":true,
        "project":"linked","include_references":true})
    );

    // A warning may demote A only when both hits actually fit.
    for (budget, ids) in [(128, vec![A]), (500, vec![B, A])] {
        let args =
            serde_json::from_value(json!({"query":"style","limit":2,"budget":budget})).unwrap();
        let reply = serde_json::to_value(server.anki_search(Parameters(args)).await).unwrap();
        let text = reply["content"][0]["text"].as_str().unwrap();
        let page: Value = serde_json::from_str(text).unwrap();
        let rows = page["results"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| r["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(rows.last().unwrap()["checkout"], "symbol_missing");
        assert_eq!(page["has_more"], budget == 128);
        assert_eq!(page["truncated"], budget == 128);
        assert!(text.len() <= budget * 3);
        assert_eq!(page["budget"]["used"], text.len().div_ceil(3));
    }
}

#[tokio::test]
async fn retry_stops_when_the_project_link_changes() {
    let busy = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":{"code":"busy","message":"Retry"}}),
    );
    let (_dir, server, mut rx) = fixture(vec![busy]).await;
    let link = server.cwd.join(".anki.toml");
    fs::write(&link, "[project]\nid='old'").unwrap();
    let args = serde_json::from_value(json!({"memories":[fact("fix")]})).unwrap();
    let (result, ()) = tokio::join!(server.capture(args), async {
        let (_, _, _, body) = rx.recv().await.unwrap();
        assert_eq!(body["project_id"], "old");
        fs::write(link, "[project]\nid='new'").unwrap();
    });
    assert!(result.unwrap_err().to_string().contains("scope changed"));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn invalid_receipt_ids_leave_reviews_pending() {
    let bad = [
        json!({"saved":1,"duplicates":1,"ids":[""],"project_id":"p"}),
        json!({"saved":1,"duplicates":1,"ids":["private/fixture_value"],"project_id":"p"}),
        json!({"saved":2,"duplicates":0,"ids":["a","a"],"project_id":"p"}),
        json!({"saved":1,"duplicates":1,"ids":["a"],"project_id":"wrong"}),
        json!({"saved":1,"duplicates":1,"ids":["a"],"project_id":"bad/path"}),
    ];
    let (_dir, server, mut rx) =
        fixture(bad.into_iter().map(|v| (StatusCode::OK, v)).collect()).await;
    let link = server.cwd.join(".anki.toml");
    fs::write(&link, "[project]\nid='p'").unwrap();
    for turn in ["empty", "invalid", "repeated", "mismatch", "unlinked"] {
        if turn == "unlinked" {
            fs::remove_file(&link).unwrap();
            git_repo(&server.cwd);
        }
        let id = begin(&server, turn);
        let args = batch(json!([fact("decision"), fact("preference")]), id);
        assert_eq!(capture_error(&server, args).await, UNAVAILABLE);
        assert_eq!(reminder(&server, turn), Some(id));
        assert!(rx.try_recv().is_ok());
    }
}

#[tokio::test]
async fn retries_reuse_one_key_and_receipts_follow_only_success() {
    let busy = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"error":{"code":"busy","message":"Retry"}}),
    );
    let denied = (
        StatusCode::FORBIDDEN,
        json!({"error":{"code":"forbidden","message":"Denied"}}),
    );
    let saved = (
        StatusCode::OK,
        json!({"saved":1,"duplicates":0,"ids":["mem_p"],"project_id":null}),
    );
    let malformed = (
        StatusCode::OK,
        json!({"saved":1,"duplicates":0,"ids":[],"project_id":null}),
    );
    let (_dir, server, mut rx) = fixture(vec![
        denied,
        malformed,
        busy.clone(),
        busy.clone(),
        busy.clone(),
        saved.clone(),
        saved.clone(),
        busy,
        saved,
    ])
    .await;
    fs::write(server.cwd.join(".anki.toml"), "[project]\nid='prj_a'").unwrap();
    let memories = json!([fact("preference")]);
    let mut keys = |count: usize| {
        let mut keys = vec![];
        for _ in 0..count {
            let (method, uri, h, body) = rx.try_recv().unwrap();
            assert_eq!(method, Method::POST);
            assert_eq!(uri.path(), "/api/1.0/capture");
            assert_eq!(body, json!({"memories":memories}));
            keys.push(Uuid::parse_str(h["idempotency-key"].to_str().unwrap()).unwrap());
        }
        assert!(rx.try_recv().is_err());
        keys
    };
    for (turn, count) in [("denied", 1), ("malformed", 1), ("busy", 2)] {
        let id = begin(&server, turn);
        assert!(server.capture(batch(memories.clone(), id)).await.is_err());
        assert_eq!(keys(count), vec![id; count]);
        assert!(server.capture(batch(json!([]), id)).await.is_err());
        assert_eq!(reminder(&server, turn), Some(id));
    }
    let id = begin(&server, "success");
    for count in [2, 1] {
        let mut input = memories.clone();
        if count == 2 {
            input[0]["title"] = json!(" Style  ");
        }
        server.capture(batch(input, id)).await.unwrap();
        assert_eq!(keys(count), vec![id; count]);
        assert_eq!(reminder(&server, "success"), None);
    }
    assert!(server.capture(batch(json!([]), id)).await.is_err());
    server
        .capture(serde_json::from_value(json!({"memories":memories})).unwrap())
        .await
        .unwrap();
    let generated = keys(2);
    assert_eq!(generated[0], generated[1]);
    assert_ne!(generated[0], id);
}

const A: &str = "mem_00000000-0000-4000-8000-000000000001";
const B: &str = "mem_00000000-0000-4000-8000-000000000002";

fn supports_hints() -> (StatusCode, Value) {
    (
        StatusCode::OK,
        json!({"capture":true,"background_maintenance":true}),
    )
}

fn expect_status(rx: &mut mpsc::UnboundedReceiver<Request>) {
    let (method, uri, _, body) = rx.try_recv().unwrap();
    assert_eq!(method, Method::GET);
    assert_eq!(uri.path(), "/api/1.0/status");
    assert!(body.is_null());
}

#[tokio::test]
async fn all_kinds_metadata_and_focus_use_capture_only() {
    let receipt = json!({"saved":1,"duplicates":3,"ids":[B],"project_id":"linked"});
    let (_dir, server, mut rx) = fixture_mode(
        vec![
            supports_hints(),
            (StatusCode::OK, receipt.clone()),
            (StatusCode::OK, receipt.clone()),
        ],
        "[automation]\nmode='full'",
    )
    .await;
    fs::write(server.cwd.join(".anki.toml"), "[project]\nid='linked'").unwrap();
    for (n, kinds) in [
        ["fact", "decision", "procedure", "constraint"],
        ["note", "lesson", "fix", "preference"],
    ]
    .iter()
    .enumerate()
    {
        let mut memories = json!(kinds.map(fact));
        memories[0]["tags"] = json!(["rust"]);
        memories[0]["references"] = json!([{"path":"src/lib.rs","symbol":"run"}]);
        memories[0]["importance"] = json!("high");
        memories[1]["importance"] = json!("normal");
        if kinds[3] == "preference" {
            memories[3]["references"] = json!([]);
        }
        let turn = n.to_string();
        let id = begin(&server, &turn);
        let mut args = batch(memories.clone(), id);
        let mut expected = json!({"memories":memories,"project_id":"linked"});
        if n == 0 {
            args.focus_ids = Some(vec![A.into(), A.into()]);
            expected["focus_ids"] = json!([A]);
        }
        assert_eq!(server.capture(args).await.unwrap(), receipt);
        if n == 0 {
            expect_status(&mut rx);
        }
        let (_, uri, headers, body) = rx.try_recv().unwrap();
        assert_eq!(uri.path(), "/api/1.0/capture");
        assert_eq!(headers["idempotency-key"], id.to_string());
        assert_eq!(body, expected);
        assert!(rx.try_recv().is_err());
        assert_eq!(reminder(&server, &turn), None);
    }
}

#[tokio::test]
async fn preference_references_leave_the_review_open_for_correction() {
    let saved = json!({"saved":2,"duplicates":0,"ids":[A,B],"project_id":"linked"});
    let (_dir, server, mut rx) = fixture(vec![(StatusCode::OK, saved)]).await;
    fs::write(server.cwd.join(".anki.toml"), "[project]\nid='linked'").unwrap();
    let id = begin(&server, "correct");
    let mut memories = json!([fact("decision"), fact("preference")]);
    memories[0]["references"] = json!([{"path":"style.md"}]);
    memories[1]["references"] = json!([{"path":"private/fixture_value.md"}]);
    let error = capture_error(&server, batch(memories.clone(), id))
        .await
        .to_lowercase();
    for hint in [
        "memories[1].references",
        "preference",
        "decision",
        "project",
    ] {
        assert!(error.contains(hint), "{error}");
    }
    assert!(
        error.contains("remove") || error.contains("omit"),
        "{error}"
    );
    assert!(rx.try_recv().is_err());
    let pending = capture::request_reminder(
        &server.home,
        "codex",
        "session",
        Some("correct"),
        &server.cwd,
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(pending.id, id);

    memories[1] = fact("preference");
    let reply = server
        .anki_capture(Parameters(Automatic(batch(memories.clone(), id))))
        .await;
    assert_ne!(reply.is_error, Some(true));
    let (_, uri, headers, body) = rx.try_recv().unwrap();
    assert_eq!(uri.path(), "/api/1.0/capture");
    assert_eq!(headers["idempotency-key"], id.to_string());
    assert_eq!(body["memories"], memories);
    assert!(!pending.is_current(&server.home, &server.cwd).unwrap());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn invalid_sensitive_metadata_and_focus_never_leave_the_process() {
    let (_dir, server, mut rx) = fixture_mode(vec![], "").await;
    git_repo(&server.cwd);
    let id = begin(&server, "metadata");
    for (field, value, hint) in [
        ("tags", json!(vec!["fixture_value"; 9]), "8"),
        (
            "references",
            json!(vec![json!({"path":"fixture_value"}); 5]),
            " 4 ",
        ),
        (
            "references",
            json!([{"path":"../fixture_value"}]),
            "relative",
        ),
        (
            "references",
            json!([{"path":"a","branch":"token=fixture_value"}]),
            "non-sensitive",
        ),
        ("tags", json!(["password=fixture_value"]), "non-sensitive"),
    ] {
        let mut item = fact("fact");
        item[field] = value;
        let error = capture_error(&server, batch(json!([item]), id)).await;
        assert!(error.contains(&format!("memories[0].{field}")), "{error}");
        assert!(error.contains(hint), "{error}");
    }
    for (ids, hint) in [
        (vec!["ghp_fixture_value_0123456789"], "focus_ids[0]"),
        (vec![A, "mem_ghp_fixture_value_0123456789"], "focus_ids[1]"),
        (vec![A; 9], " 8 "),
    ] {
        let mut args = batch(json!([]), id);
        args.focus_ids = Some(ids.into_iter().map(String::from).collect());
        let error = capture_error(&server, args).await;
        assert!(
            error.contains("focus_ids") && error.contains(hint),
            "{error}"
        );
        assert!(!error.contains(A));
    }
    let error = capture_error(&server, batch(json!(vec![fact("fact"); 5]), id)).await;
    assert!(error.contains("memories") && error.contains('4'), "{error}");
    for args in [
        json!({"memories":[]}),
        json!({"memories":[fact("fact")],"skip_reason":"already_known"}),
    ] {
        let error = capture_error(&server, serde_json::from_value(args).unwrap()).await;
        assert!(
            error.contains("skip_reason") && error.contains("no_durable_facts"),
            "{error}"
        );
    }
    assert_eq!(reminder(&server, "metadata"), Some(id));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn mode_gates_tool_registration_and_execution() {
    for (config, allowed) in [
        ("[automation]\nmode='capture'", true),
        ("[automation]\nmode='full'", true),
        ("[automation]\nmode='off'", false),
        ("[automation]\nmode='full'\n[capture]\nenabled=false", false),
    ] {
        let (_dir, server, mut rx) = fixture_mode(vec![], config).await;
        assert_eq!(server.tool_router.has_route("anki_capture"), allowed);
        assert!(!server.tool_router.has_route("anki_maintain"));
        let empty = || {
            serde_json::from_value(json!({"memories":[],"skip_reason":"no_durable_facts"})).unwrap()
        };
        assert_eq!(server.capture(empty()).await.is_ok(), allowed);
        fs::write(server.home.join("config.toml"), "[automation]\nmode='full'").unwrap();
        assert_eq!(server.capture(empty()).await.is_ok(), allowed);
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn hints_without_project_facts_omit_scope_and_bind_retries() {
    let empty = json!({"saved":0,"duplicates":0,"ids":[],"project_id":null});
    let shared = json!({"saved":1,"duplicates":0,"ids":[B],"project_id":null});
    let (_dir, server, mut rx) = fixture(vec![
        supports_hints(),
        (StatusCode::BAD_GATEWAY, json!({})),
        (StatusCode::OK, empty.clone()),
        supports_hints(),
        (StatusCode::OK, shared.clone()),
    ])
    .await;
    fs::write(server.cwd.join(".anki.toml"), "[project]\nid='linked'").unwrap();
    let id = begin(&server, "hints");
    let hints = |focus: &str| {
        serde_json::from_value(
            json!({"review_id":id,"memories":[],"skip_reason":"already_known","focus_ids":[focus]}),
        )
        .unwrap()
    };
    assert_eq!(server.capture(hints(A)).await.unwrap(), empty);
    expect_status(&mut rx);
    for _ in 0..2 {
        let (_, uri, headers, body) = rx.try_recv().unwrap();
        assert_eq!(uri.path(), "/api/1.0/capture");
        assert_eq!(headers["idempotency-key"], id.to_string());
        assert_eq!(body, json!({"memories":[],"focus_ids":[A]}));
    }
    assert!(server.capture(hints(B)).await.is_err());
    assert_eq!(reminder(&server, "hints"), None);
    let args = json!({"memories":[fact("preference")],"focus_ids":[A]});
    assert_eq!(
        server
            .capture(serde_json::from_value(args.clone()).unwrap())
            .await
            .unwrap(),
        shared
    );
    expect_status(&mut rx);
    assert_eq!(rx.try_recv().unwrap().3, args);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn legacy_or_unavailable_status_preserves_notes_and_pins_the_retry_body() {
    for status in [
        (StatusCode::OK, json!({"capture":true,"maintenance":true})),
        (
            StatusCode::OK,
            json!({"capture":true,"background_maintenance":false}),
        ),
        (StatusCode::NOT_FOUND, json!({})),
    ] {
        let receipt = json!({"saved":1,"duplicates":0,"ids":[B],"project_id":"linked"});
        let (_dir, server, mut rx) = fixture(vec![
            status.clone(),
            (StatusCode::BAD_GATEWAY, json!({})),
            (StatusCode::OK, receipt.clone()),
            supports_hints(),
            (StatusCode::OK, receipt.clone()),
            status,
        ])
        .await;
        fs::write(server.cwd.join(".anki.toml"), "[project]\nid='linked'").unwrap();
        let id = begin(&server, "old");
        let memories = json!([fact("decision")]);
        for attempts in [2, 1] {
            let mut args = batch(memories.clone(), id);
            args.focus_ids = Some(vec![A.into()]);
            assert_eq!(server.capture(args).await.unwrap(), receipt);
            expect_status(&mut rx);
            for _ in 0..attempts {
                let (method, uri, headers, body) = rx.try_recv().unwrap();
                assert_eq!(method, Method::POST);
                assert_eq!(uri.path(), "/api/1.0/capture");
                assert_eq!(headers["idempotency-key"], id.to_string());
                assert_eq!(body, json!({"memories":memories,"project_id":"linked"}));
            }
        }
        assert_eq!(reminder(&server, "old"), None);
        let mut only = batch(json!([]), begin(&server, "only"));
        only.focus_ids = Some(vec![A.into()]);
        assert_eq!(server.capture(only).await.unwrap()["saved"], 0);
        expect_status(&mut rx);
        assert!(rx.try_recv().is_err());
        assert_eq!(reminder(&server, "only"), None);
    }
}
