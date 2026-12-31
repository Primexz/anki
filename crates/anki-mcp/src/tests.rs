use super::*;
use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    time::{Duration, timeout},
};

#[test]
fn lossless_pagination_across_heading_levels_and_escapes() {
    let section = format!(
        "## **Setup**\n```\n# example\n```\n### Next\n{}\n",
        "💾\n\"\u{1}你好".repeat(90)
    );
    let memory = json!({"id":"mem","revision":2,"content":format!("intro\n{section}## End\n"),"summary":"short"});
    let mut get: Get =
        serde_json::from_value(json!({"id":"mem","revision":2,"section":" SetUP ","budget":128}))
            .unwrap();
    let mut full = String::new();
    loop {
        let page = output::page(&memory, &get, 384).unwrap();
        assert!(page.to_string().len() <= 384);
        full.push_str(page["content"].as_str().unwrap());
        let Some(next) = page["next_offset"].as_u64() else {
            break;
        };
        assert_eq!(next as usize, full.chars().count());
        get.offset = Some(next as usize);
    }
    assert_eq!(full, section);
    get.section = Some("example".into());
    assert_eq!(
        output::page(&memory, &get, 384).unwrap_err().to_string(),
        "heading not found"
    );
    get.summary = true;
    get.offset = None;
    get.section = None;
    assert_eq!(
        output::page(&memory, &get, 384).unwrap()["summary"],
        "short"
    );
    get.revision = Some(3);
    assert!(output::page(&memory, &get, 384).is_err());
}

#[test]
fn pagination_stops_if_a_redirect_changes_identity_at_the_same_revision() {
    let redirected = json!({
        "id":"target", "redirected_from":"source", "revision":7,
        "summary":"short", "content":"# Setup\nnew text"
    });
    let mut get: Get =
        serde_json::from_value(json!({"id":"source","revision":7,"offset":0})).unwrap();
    let first = output::page(&redirected, &get, 384).unwrap();
    assert_eq!(first["id"], "target");
    get.offset = Some(1);
    for (summary, section) in [(false, None), (true, None), (false, Some("Setup"))] {
        get.summary = summary;
        get.section = section.map(str::to_owned);
        assert!(
            output::page(&redirected, &get, 384)
                .unwrap_err()
                .to_string()
                .contains("redirected")
        );
    }
    get.id = first["id"].as_str().unwrap().into();
    assert_eq!(
        output::page(&redirected, &get, 384).unwrap()["content"],
        " Setup\nnew text"
    );
}

#[test]
fn strict_paths_schemas_and_limits() {
    assert!(
        serde_json::from_value::<Remember>(json!({
            "idempotency_key":"invalid","title":"t","kind":"note","content":"data"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<Manage>(json!({
            "idempotency_key":"invalid","action":"merge","id":"a","revision":1
        }))
        .is_err()
    );
    for bad in ["..", "%2f", "../admin/credentials", "a?b", "foo/bar", ""] {
        assert!(memory_path(bad).is_err());
    }
    assert!(
        serde_json::from_value::<Update>(json!({"id":"a","revision":1,"actor":"owner"})).is_err()
    );
    let long = json!({"truncated":false,"has_more":false,"results":[{"id":"a","revision":1,"title":"Heading","snippet":"📖".repeat(150)}]});
    let result = output::list(&long, "results", 0, 2, 384).unwrap();
    assert_eq!(result["truncated"], true);
    assert_eq!(result["results"][0]["id"], "a");
    assert!(result.to_string().len() <= 384);
    let lists = json!({"candidates":[{"id":"a"},{"id":"b"}]});
    let first = output::list(&lists, "candidates", 0, 1, 512).unwrap();
    assert_eq!(first["next_offset"], 1);
    let g = output::graph(
        &json!({"nodes":[{"id":"a","content":"private"}],"edges":[{"source":"a","target":"b"}]}),
        512,
    )
    .unwrap();
    assert_eq!(g["nodes"], json!([{"id":"a"}]));
    assert_eq!(g["edges"], json!([]));
    assert_eq!(g["truncated"], true);
}

#[test]
fn graph_reports_server_and_local_truncation() {
    let mut graph = json!({"nodes":[{"id":"a"}],"edges":[]});
    assert_eq!(output::graph(&graph, 384).unwrap()["truncated"], false);
    graph["truncated"] = json!(true);
    assert_eq!(output::graph(&graph, 384).unwrap()["truncated"], true);
    graph["truncated"] = json!(false);
    graph["nodes"][0]["title"] = json!("x".repeat(400));
    assert_eq!(output::graph(&graph, 384).unwrap()["truncated"], true);
}

#[test]
fn search_preserves_the_final_hit_and_explanation_when_the_wrapper_overflows() {
    let hit = |id: &str| {
        let mut row = json!({"id":id,"revision":7,"title":"Setup","score":0.8,
            "explanation":{"exact_title":{"rank":1}},"snippet":""});
        let room = 2990 - row.to_string().len();
        row["snippet"] = json!("文\n\"".repeat(room / 7));
        row
    };
    let response = json!({"results":[hit("a"), hit("b")], "has_more":false, "truncated":false,
        "budget":{"requested":2000,"used":1999,"estimated":true}});
    let cap = 2000 * 3;
    assert!(response["results"].to_string().len() < cap && response.to_string().len() > cap);
    let result = output::list(&response, "results", 0, 10, cap).unwrap();
    assert!(result.to_string().len() <= cap);
    assert_eq!(result["results"][0], response["results"][0]);
    let mut second = response["results"][1].clone();
    let snippet = result["results"][1]["snippet"].as_str().unwrap();
    assert!(snippet.len() > 1000 && second["snippet"].as_str().unwrap().starts_with(snippet));
    second["snippet"] = json!(snippet);
    assert_eq!(result["results"][1], second);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["has_more"], false);
}

#[test]
fn scoped_search_shares_encoded_space_and_counts_the_final_json() {
    let long = "文📖\n\"\\\u{1}".repeat(120);
    let response = json!({
        "results":[
            {"id":"a","revision":1,"snippet":long},
            {"id":"b","revision":2,"snippet":long,"checkout":"changed"},
            {"id":"c","revision":3,"snippet":"short"}
        ],
        "budget":{"requested":2600,"used":2000,"estimated":true}
    });
    for budget in [128, 300, 2000, 100_000] {
        let out = output::scoped_search(response.clone(), "", 3, 3 * budget).unwrap();
        let text = out.to_string();
        assert!(text.len() <= 3 * budget);
        assert_eq!(out["budget"]["requested"], budget);
        assert_eq!(out["budget"]["used"], text.len().div_ceil(3));
        assert_eq!(out["budget"]["estimated"], true);
        assert_eq!(out["has_more"], false);
        assert_eq!(out["truncated"], budget < 2000);
        let rows = &out["results"];
        assert_eq!(rows[0]["id"], "a");
        assert_eq!(rows[1]["id"], "b");
        assert_eq!(rows[1]["checkout"], "changed");
        assert_eq!(rows[2], response["results"][2]);
        for i in 0..2 {
            let snippet = rows[i]["snippet"].as_str().unwrap();
            assert!(long.starts_with(snippet) && snippet.len() >= 24);
        }
        if budget >= 2000 {
            assert_eq!(rows, &response["results"]);
        }
    }
}

#[test]
fn scoped_search_keeps_late_matches_in_tight_escaped_windows() {
    let hit = |id: &str, snippet: String| {
        json!({
            "id":id.repeat(40),"revision":1,"title":"Style",
            "checkout":"changed","snippet":snippet
        })
    };
    let response = json!({"results":[
        hit("a", format!("{}Needle📖{}", "文\n\"\\".repeat(60), "\u{1}".repeat(30))),
        hit("b", format!("{}Needle📖", "\u{1}".repeat(80)))
    ]});
    for query in ["needle📖", "absent needle📖"] {
        let out = output::scoped_search(response.clone(), query, 2, 384).unwrap();
        assert!(out.to_string().len() <= 384);
        assert_eq!(out["budget"]["used"], out.to_string().len().div_ceil(3));
        assert_eq!(out["has_more"], false);
        assert_eq!(out["truncated"], true);
        for i in 0..2 {
            assert_eq!(out["results"][i]["id"], response["results"][i]["id"]);
            assert_eq!(out["results"][i]["checkout"], "changed");
            let window = out["results"][i]["snippet"].as_str().unwrap();
            assert!(
                response["results"][i]["snippet"]
                    .as_str()
                    .unwrap()
                    .contains(window)
            );
            assert!(window.contains("Needle📖"), "{window:?}");
        }
    }
}

#[test]
fn scoped_search_reports_omitted_hits_and_preserves_server_flags() {
    let row = json!({"id":"a","revision":1,"title":"x".repeat(150),"snippet":"abc"});
    let mut response = json!({"results":[row,row]});
    let out = output::scoped_search(response.clone(), "", 2, 384).unwrap();
    assert_eq!(out["results"], json!([row]));
    assert_eq!(out["has_more"], true);
    assert_eq!(out["truncated"], true);
    response["has_more"] = json!(true);
    response["truncated"] = json!(true);
    let out = output::scoped_search(response.clone(), "", 2, 6000).unwrap();
    assert_eq!(out["results"], response["results"]);
    assert_eq!(out["has_more"], true);
    assert_eq!(out["truncated"], true);
}

#[test]
fn compact_hit_keeps_checkout_and_id_under_the_minimum_budget() {
    let response = json!({
        "results":[{"id":"a","revision":7,"title":"Title".repeat(60),
            "checkout":"symbol_missing","explanation":{"notes":"x".repeat(500)},
            "snippet":"文".repeat(100)}],
        "budget":{"requested":128,"used":128,"estimated":true}
    });
    let result = output::list(&response, "results", 0, 1, 384).unwrap();
    assert!(result.to_string().len() <= 384);
    assert_eq!(result["truncated"], true);
    let hit = &result["results"][0];
    assert_eq!(hit["id"], "a");
    assert_eq!(hit["revision"], 7);
    assert_eq!(hit["checkout"], "symbol_missing");
    assert!(hit["snippet"].as_str().unwrap().starts_with('文'));
}

#[test]
fn first_hit_compacts_only_when_the_first_character_cannot_fit() {
    let mut response = json!({
        "results":[{"id":"a","revision":7,"title":"Setup","score":0.8,"snippet":""}],
        "has_more":false, "truncated":false
    });
    let overhead = response.to_string().len();
    response["results"][0]["snippet"] = json!("📖".repeat(20));
    for room in 1..=4 {
        let cap = overhead + room;
        let result = output::list(&response, "results", 0, 1, cap).unwrap();
        assert!(result.to_string().len() <= cap);
        let hit = &result["results"][0];
        assert_eq!(hit["id"], "a");
        assert_eq!(hit.get("score").is_some(), room == 4);
        assert!(hit["snippet"].as_str().unwrap().starts_with('📖'));
        assert_eq!(result["truncated"], true);
        assert_eq!(result["has_more"], false);
    }
}

#[test]
fn review_uses_the_server_cursor_unless_budget_reduces_the_page() {
    let rows = json!({
        "candidates":[{"id":"a","reason":"x".repeat(155)},{"id":"b","reason":"y".repeat(155)}],
        "next_offset":132
    });
    let first = output::list(&rows, "candidates", 130, 2, 384).unwrap();
    assert_eq!(first["candidates"].as_array().unwrap().len(), 1);
    assert_eq!(first["next_offset"], 131);
    assert_eq!(
        output::list(&rows, "candidates", 130, 2, 1024).unwrap()["next_offset"],
        132
    );
    let last = json!({"candidates":[{"id":"b","reason":"duplicate"}]});
    let end = output::list(&last, "candidates", 131, 2, 384).unwrap();
    assert_eq!(end["candidates"], last["candidates"]);
    assert!(end.get("next_offset").is_none());
}

const TOKEN: &str = "opaque:preview+/fixture=";

#[tokio::test]
async fn sdk_negotiates_and_routes_only_agent_tools() {
    timeout(Duration::from_secs(8), rpc(true)).await.unwrap()
}

#[tokio::test]
async fn opt_out_hides_capture_and_denies_direct_calls() {
    timeout(Duration::from_secs(8), rpc(false)).await.unwrap()
}

async fn rpc(enabled: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let app=Router::new().fallback(move |method:Method,uri:Uri,h:HeaderMap,b:Bytes| {
        let body=serde_json::from_slice::<Value>(&b).unwrap_or_default();
        let mut status=StatusCode::OK;
        let response=match uri.path(){
            "/api/1.0/memories/long"=>json!({"id":"long","revision":4,"content":"文".repeat(12000)}),
            "/api/1.0/capture"=>json!({"saved":1,"duplicates":0,"ids":["mem_new"],"project_id":"prj_a"}),
            "/api/1.0/maintenance/merge" if body["preview"]==true => json!({
                "source":"b","target":"a","source_revision":2,"target_revision":1,
                "preview":true,"preview_token":TOKEN,"affected_edges":3,"content":"文".repeat(2000)
            }),
            "/api/1.0/maintenance/merge" if body["preview_token"]!=TOKEN => {
                status=StatusCode::PRECONDITION_FAILED;
                json!({"error":{"code":"stale_preview","message":"Links changed."}})
            }
            "/api/1.0/maintenance/merge"=>json!({"preview":false,"id":"mrg_1"}),
            "/api/1.0/maintenance/undo"=>json!({"id":"mrg_1","undone":true}),
            "/api/1.0/maintenance/review"=>json!({
                "candidates":[{"id":"a","reason":"x".repeat(155)},{"id":"b","reason":"x".repeat(155)}],
                "next_offset":132
            }),
            _=>json!({"id":"a","revision":2,"content":"data","results":[],"nodes":[],"edges":[]}),
        };
        tx.send((method,uri,h,body)).unwrap();
        async move {(status,Json(response))}
    });
    let fake = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("repo");
    std::fs::create_dir_all(cwd.join(".git")).unwrap();
    std::fs::write(cwd.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let link = cwd.join(".anki.toml");
    std::fs::write(&link, "[project]\nid='prj_a'").unwrap();
    if !enabled {
        std::fs::write(temp.path().join("config.toml"), "[capture]\nenabled=false\n[mcp]\ndefault_budget=3800\nmax_budget=100000\ndefault_limit=75").unwrap();
    }
    let server = Anki::new(
        Client::connect(&endpoint, "fixture").unwrap(),
        temp.path().into(),
        cwd,
    )
    .unwrap();
    let (default_limit, other_limit) = if enabled { (10, 75) } else { (75, 10) };
    for (action, method) in [("link", Method::POST), ("unlink", Method::DELETE)] {
        let args = json!({"action":action,"source":"a","target":"b","relation":"depends_on","limit":default_limit});
        server
            .graph(serde_json::from_value(args.clone()).unwrap(), 384)
            .await
            .unwrap();
        let (sent, uri, _, body) = requests.recv().await.unwrap();
        assert_eq!(sent, method);
        assert_eq!(uri.path(), "/api/1.0/relations");
        assert_eq!(
            body,
            json!({"source":"a","target":"b","relation":"depends_on"})
        );
        for (field, value) in [
            ("root", json!("a")),
            ("project", json!("prj_a")),
            ("limit", json!(other_limit)),
        ] {
            let mut invalid = args.clone();
            invalid[field] = value;
            let error = server
                .graph(serde_json::from_value(invalid).unwrap(), 384)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "unexpected browse fields");
            assert!(requests.try_recv().is_err());
        }
    }
    let (io, rpc) = tokio::io::duplex(65536);
    let archive: Manage = serde_json::from_value(json!({
        "action":"archive","id":"a","revision":1,
        "idempotency_key":"29329d2a-91f7-44b3-b294-f8488ed7e811"
    }))
    .unwrap();
    assert!(server.manage(archive).await.is_err());
    for rejected in [
        json!({"action":"merge","id":"a","revision":1,"source":"b","source_revision":2,"content":"merged","preview":false}),
        json!({"action":"merge","id":"a","revision":1,"source":"b","source_revision":2,"content":"merged","preview":false,"preview_token":"  "}),
        json!({"action":"merge","id":"a","revision":1,"source":"b","source_revision":2,"content":"merged","preview_token":TOKEN}),
        json!({"action":"merge","id":"a","source":"b","source_revision":2,"content":"merged","preview":false,"preview_token":TOKEN}),
        json!({"action":"merge","id":"a","revision":1,"source":"b","content":"merged","preview":false,"preview_token":TOKEN}),
        json!({"action":"archive","id":"a"}),
        json!({"action":"undo","id":"mrg_1","revision":1}),
        json!({"action":"undo","id":"mrg_1","preview_token":TOKEN}),
    ] {
        assert!(
            server
                .manage(serde_json::from_value(rejected).unwrap())
                .await
                .is_err()
        );
    }
    assert!(requests.try_recv().is_err());
    for action in ["link", "unlink"] {
        let args=serde_json::from_value(json!({"action":action,"relation":"supersedes","source":"a","target":"b","source_revision":2})).unwrap();
        assert!(server.graph(args, 1024).await.is_err());
    }
    let service =
        tokio::spawn(async move { server.serve(io).await.unwrap().waiting().await.unwrap() });
    let (read, mut write) = tokio::io::split(rpc);
    let mut lines = BufReader::new(read).lines();
    macro_rules! send {
        ($value:expr) => {{
            write
                .write_all(format!("{}\n", $value).as_bytes())
                .await
                .unwrap();
        }};
    }
    macro_rules! receive {
        () => {
            serde_json::from_str::<Value>(&lines.next_line().await.unwrap().unwrap()).unwrap()
        };
    }
    send!(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}})
    );
    let init = receive!();
    assert!(init["result"]["capabilities"]["tools"].is_object());
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(instructions.len() <= 512);
    assert!(instructions.contains("file or symbol"));
    assert!(instructions.to_lowercase().contains("request approval"));
    assert_eq!(instructions.contains("anki_capture"), enabled);
    assert_eq!(instructions.contains("skip_reason"), enabled);
    assert!(instructions.contains("checkout"));
    assert_eq!(instructions.contains("focus_ids"), enabled);
    assert_eq!(instructions.contains("references"), enabled);
    send!(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    send!(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let listing = receive!();
    let tools = listing["result"]["tools"].as_array().unwrap();
    let search = tools.iter().find(|t| t["name"] == "anki_search").unwrap();
    let guidance = search["description"].as_str().unwrap();
    assert!(guidance.contains("unfamiliar code"));
    assert!(guidance.contains("context is still missing"));
    let schema = &search["inputSchema"];
    assert!(schema["properties"].get("include_references").is_none());
    assert_eq!(schema["required"], json!(["query"]));
    for tool in tools {
        let props = &tool["inputSchema"]["properties"];
        let name = tool["name"].as_str().unwrap();
        if matches!(
            name,
            "anki_search" | "anki_get" | "anki_graph" | "anki_review"
        ) {
            assert_eq!(
                props["budget"]["default"],
                if enabled { 2000 } else { 3800 }
            );
            assert_eq!(
                props["budget"]["maximum"],
                if enabled { 16000 } else { 100000 }
            );
            assert_eq!(props["budget"]["minimum"], 128);
            if name != "anki_get" {
                assert_eq!(props["limit"]["default"], default_limit);
                assert_eq!(
                    props["limit"]["maximum"],
                    if name == "anki_search" { 100 } else { 500 }
                );
            }
        }
    }
    let semantic = &schema["properties"]["semantic"];
    assert_eq!(semantic["default"], true);
    assert_eq!(semantic["type"], json!(["boolean", "null"]));
    if !enabled {
        for (i, args, budget, limit) in [
            (0, json!({"query":"abc"}), 5800, 75),
            (
                1,
                json!({"query":"abc","budget":100000,"limit":100}),
                100000,
                100,
            ),
            (2, json!({"query":"abc","budget":128,"limit":1}), 328, 1),
        ] {
            send!(
                json!({"jsonrpc":"2.0","id":400+i,"method":"tools/call","params":{"name":"anki_search","arguments":args}})
            );
            assert_ne!(receive!()["result"]["isError"], true);
            let (_, uri, _, body) = requests.recv().await.unwrap();
            assert_eq!(uri.path(), "/api/1.0/search");
            assert_eq!(body["budget"], budget);
            assert_eq!(body["limit"], limit);
            assert_eq!(body["semantic"], true);
        }
        send!(
            json!({"jsonrpc":"2.0","id":403,"method":"tools/call","params":{"name":"anki_get","arguments":{"id":"long"}}})
        );
        let page = receive!();
        let text = page["result"]["content"][0]["text"].as_str().unwrap();
        assert!((6145..=3800 * 3).contains(&text.len()));
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            parsed["next_offset"],
            parsed["content"].as_str().unwrap().chars().count()
        );
        assert_eq!(
            requests.recv().await.unwrap().1.path(),
            "/api/1.0/memories/long"
        );
        for (i, tool, target) in [
            (0, "anki_graph", "/api/1.0/graph?project=prj_a&limit=75"),
            (
                1,
                "anki_review",
                "/api/1.0/maintenance/review?project=prj_a&offset=0&limit=75",
            ),
        ] {
            send!(
                json!({"jsonrpc":"2.0","id":404+i,"method":"tools/call","params":{"name":tool,"arguments":{}}})
            );
            assert_ne!(receive!()["result"]["isError"], true);
            assert_eq!(requests.recv().await.unwrap().1.to_string(), target);
        }
        assert_eq!(tools.len(), 7);
        assert!(!tools.iter().any(|t| t["name"] == "anki_capture"));
        send!(
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"anki_capture","arguments":{"memories":[]}}})
        );
        let reply = receive!();
        assert!(
            reply["error"].is_object() || reply["result"]["isError"] == true,
            "{reply}"
        );
        assert!(requests.try_recv().is_err());
        write.shutdown().await.unwrap();
        service.await.unwrap();
        fake.abort();
        return;
    }
    assert_eq!(tools.len(), 8);
    assert!(!tools.iter().any(|t| t["name"] == "anki_maintain"));
    assert!(!instructions.contains("anki_maintain"));
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object");
        if t["name"] == "anki_capture" {
            let schema = &t["inputSchema"];
            assert_eq!(schema["additionalProperties"], false);
            assert_eq!(schema["required"], json!(["memories"]));
            let props = &schema["properties"];
            assert_eq!(props.as_object().unwrap().len(), 4);
            let reason = &props["skip_reason"];
            let reason = reason["$ref"]
                .as_str()
                .map_or(reason, |path| schema.pointer(&path[1..]).unwrap());
            assert_eq!(
                reason["enum"],
                json!([
                    "no_durable_facts",
                    "already_known",
                    "insufficient_evidence",
                    "sensitive_content"
                ])
            );
            assert_eq!(props["focus_ids"]["maxItems"], 8);
            assert_eq!(props["review_id"]["format"], "uuid");
            assert_eq!(props["memories"]["maxItems"], 4);
            let item = &props["memories"]["items"];
            let item = item["$ref"]
                .as_str()
                .map_or(item, |path| schema.pointer(&path[1..]).unwrap());
            assert_eq!(item["additionalProperties"], false);
            assert_eq!(item["properties"]["title"]["maxLength"], 120);
            assert_eq!(item["properties"]["content"]["maxLength"], 800);
            assert_eq!(item["properties"]["tags"]["maxItems"], 8);
            let references = &item["properties"]["references"];
            assert_eq!(references["maxItems"], 4);
            assert!(
                references["description"]
                    .as_str()
                    .unwrap()
                    .to_lowercase()
                    .contains("preference")
            );
        }
        if matches!(t["name"].as_str(), Some("anki_remember" | "anki_manage")) {
            let schema = &t["inputSchema"]["properties"]["idempotency_key"];
            assert!(
                schema.is_object() && schema.to_string().contains("uuid"),
                "{schema}"
            );
        }
    }
    let marker = "sensitive-fixture-value";
    for (index, args) in [
        json!({"memories":[],(marker):true}),
        json!({"memories":[],"review_id":marker}),
        json!({"memories":[],"skip_reason":marker}),
        json!({"memories":marker}),
        json!({"memories":[marker]}),
        json!({"memories":[{"kind":marker,"title":"t","content":"c"}]}),
        json!({"memories":[{"kind":"fix","title":"t","content":"c",(marker):true}]}),
    ]
    .into_iter()
    .enumerate()
    {
        send!(
            json!({"jsonrpc":"2.0","id":300+index,"method":"tools/call","params":{"name":"anki_capture","arguments":args}})
        );
        let reply = receive!();
        assert_eq!(reply["result"]["isError"], true);
        assert!(!reply.to_string().contains(marker));
        assert!(
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Invalid automatic memory arguments")
        );
    }
    send!(
        json!({"jsonrpc":"2.0","id":316,"method":"tools/call","params":{
            "name":"anki_capture","arguments":{"memories":[{
                "kind":"preference","title":"Style","content":"Use sentence case.",
                "references":[{"path":"private/guide.md"}]
            }]}
        }})
    );
    let reply = receive!();
    assert_eq!(reply["result"]["isError"], true);
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("memories[0].references"), "{text}");
    assert!(!reply.to_string().contains("private/guide.md"));
    assert!(requests.try_recv().is_err());
    send!(
        json!({"jsonrpc":"2.0","id":317,"method":"tools/call","params":{"name":"anki_maintain","arguments":{}}})
    );
    let reply = receive!();
    assert!(reply["error"].is_object() || reply["result"]["isError"] == true);
    assert!(requests.try_recv().is_err());
    // Keep this MCP session open across relinking, unlinking and a broken link.
    let mut id = 500;
    let broken = Some("private-invalid-link");
    for (binding, explicit, expected) in [
        (Some("[project]\nid='prj_b'"), false, Ok(Some("prj_b"))),
        (None, false, Ok(None)),
        (broken, false, Err("Invalid local project link")),
        (broken, true, Ok(Some("prj_c"))),
    ] {
        match binding {
            Some(contents) => std::fs::write(&link, contents).unwrap(),
            None => std::fs::remove_file(&link).unwrap(),
        }
        for (name, mut args) in [
            ("anki_search", json!({"query":"abc"})),
            (
                "anki_remember",
                json!({"title":"t","kind":"note","content":"private fixture"}),
            ),
            ("anki_graph", json!({})),
            ("anki_review", json!({})),
        ] {
            let key = if name == "anki_remember" {
                "project_id"
            } else {
                "project"
            };
            if explicit {
                args[key] = json!("prj_c");
            }
            id += 1;
            send!(
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})
            );
            let reply = receive!();
            let project = match expected {
                Err(message) => {
                    assert_eq!(reply["result"]["isError"], true);
                    assert_eq!(reply["result"]["content"][0]["text"], message);
                    assert!(requests.try_recv().is_err());
                    continue;
                }
                Ok(project) => project,
            };
            assert_ne!(reply["result"]["isError"], true);
            let (_, uri, _, body) = requests.try_recv().unwrap();
            if let Some(query) = uri.query() {
                let scope = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "project");
                assert_eq!(scope.as_ref().map(|(_, v)| v.as_ref()), project);
            } else {
                assert_eq!(body[key], json!(project));
            }
        }
    }
    send!(
        json!({"jsonrpc":"2.0","id":520,"method":"tools/call","params":{"name":"anki_remember",
        "arguments":{"title":"t","kind":"note","content":"data","shared":true}}})
    );
    assert_ne!(receive!()["result"]["isError"], true);
    assert_eq!(
        requests.try_recv().unwrap().3.get("project_id"),
        Some(&Value::Null)
    );
    std::fs::write(&link, "[project]\nid='prj_a'").unwrap();
    for (index,(name,args,route)) in [
        ("anki_search",json!({"query":"abc"}),"POST /api/1.0/search"),
        ("anki_search",json!({"query":"abc","semantic":null}),"POST /api/1.0/search"),
        ("anki_search",json!({"query":"abc","semantic":true}),"POST /api/1.0/search"),
        ("anki_search",json!({"query":"abc","semantic":false}),"POST /api/1.0/search"),
        ("anki_capture",json!({"memories":[{"title":"  Protocol ","content":" Use JSON. ","kind":"decision"}]}),"POST /api/1.0/capture"),
        ("anki_get",json!({"id":"a"}),"GET /api/1.0/memories/a"),
        ("anki_remember",json!({"title":"t","kind":"note","content":"data","shared":true}),"POST /api/1.0/memories"),
        ("anki_update",json!({"id":"a","revision":1,"tags":[]}),"PATCH /api/1.0/memories/a"),
        ("anki_graph",json!({}),"GET /api/1.0/graph?project=prj_a&limit=10"),
        ("anki_graph",json!({"action":"link","source":"a","target":"b","relation":"supersedes","source_revision":1,"target_revision":3}),"POST /api/1.0/relations"),
        ("anki_graph",json!({"action":"unlink","source":"a","target":"b","relation":"supersedes","source_revision":1,"target_revision":4}),"DELETE /api/1.0/relations"),
        ("anki_graph",json!({"action":"link","source":"a","target":"b","relation":"depends_on"}),"POST /api/1.0/relations"),
        ("anki_review",json!({"reason":"duplicate","offset":130,"limit":500,"budget":128}),"GET /api/1.0/maintenance/review?project=prj_a&reason=duplicate&offset=130&limit=500"),
        ("anki_manage",json!({"action":"merge","id":"a","revision":1,"source":"b","source_revision":2,"content":"merged"}),"POST /api/1.0/maintenance/merge"),
        ("anki_manage",json!({"action":"restore","id":"a","revision":1,"restore_revision":1}),"POST /api/1.0/memories/a/restore"),
        ("anki_manage",json!({"action":"archive","id":"a","revision":1}),"POST /api/1.0/memories/a/archive"),
    ].into_iter().enumerate() {
        send!(json!({"jsonrpc":"2.0","id":index+3,"method":"tools/call","params":{"name":name,"arguments":args}}));
        let reply=receive!();
        assert!(reply["result"]["content"][0]["text"].is_string() && reply["result"]["isError"]!=true,"{reply}");
        let (method,uri,h,body)=requests.recv().await.unwrap();
        assert_eq!(format!("{method} {uri}"),route);
        assert_eq!(h["authorization"],"Bearer fixture");
        if args.get("relation").is_some(){
            let mut expected=args.clone();
            expected.as_object_mut().unwrap().remove("action");
            assert_eq!(body,expected);
        }
        if args.get("revision").is_some(){assert_eq!(h["if-match"],"\"1\"");}
        if name=="anki_remember"||args["action"]=="merge" {assert!(h.contains_key("idempotency-key"));}
        if name=="anki_remember" {assert_eq!(body.get("project_id"),Some(&Value::Null));}
        if name=="anki_update" {assert_eq!(body,json!({"tags":[]}));}
        let data:Value=serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        if args["action"]=="merge" {
            assert_eq!(body["preview"],true);
            assert!(body.get("preview_token").is_none());
            assert_eq!(data["preview_token"],TOKEN);
            assert_eq!(data["truncated"],true);
            assert!(data.get("content").is_none());
        }
        if name=="anki_review" {
            assert_eq!(data["next_offset"],131);
            assert_eq!(data["candidates"][0]["id"],"a");
        }
        if name=="anki_search" {
            assert_eq!(body["project"],"prj_a");
            assert_eq!(body["budget"],4000);
            assert_eq!(body["limit"],10);
            assert_eq!(body["semantic"],args["semantic"]!=false);
        }
        if name=="anki_capture" {
            assert!(uuid::Uuid::parse_str(h["idempotency-key"].to_str().unwrap()).is_ok());
            assert_eq!(body,json!({"project_id":"prj_a","memories":[{"title":"Protocol","content":"Use JSON.","kind":"decision"}]}));
            assert_eq!(data,json!({"saved":1,"duplicates":0,"ids":["mem_new"],"project_id":"prj_a"}));
            assert!(requests.try_recv().is_err());
        }
    }
    for (name, path, args) in [
        (
            "anki_remember",
            "/api/1.0/memories",
            json!({
                "title":"t", "kind":"note", "content":"data",
                "idempotency_key":"00c07718-7356-47d7-ab61-faf9ff585df8"
            }),
        ),
        (
            "anki_manage",
            "/api/1.0/maintenance/merge",
            json!({
                "action":"merge", "id":"a", "revision":1, "source":"b", "source_revision":2,
                "content":"merged", "preview":false,"preview_token":TOKEN,
                "idempotency_key":"2396c445-2e6a-4bdb-b31b-a261883c2823"
            }),
        ),
    ] {
        let mut previous = None;
        for id in 100..102 {
            send!(
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})
            );
            let reply = receive!();
            assert!(
                reply["result"].is_object() && reply["result"]["isError"] != true,
                "{reply}"
            );
            let (method, uri, headers, body) = requests.recv().await.unwrap();
            assert_eq!(method, Method::POST);
            assert_eq!(uri.path(), path);
            assert_eq!(
                headers["idempotency-key"],
                args["idempotency_key"].as_str().unwrap()
            );
            assert!(body.get("idempotency_key").is_none());
            if name == "anki_remember" {
                assert_eq!(body["project_id"], "prj_a");
            }
            if name == "anki_manage" {
                assert_eq!(headers["if-match"], "\"1\"");
                assert_eq!(
                    body,
                    json!({"preview":false,"target":"a","source":"b","target_revision":1,
                    "source_revision":2,"content":"merged","preview_token":TOKEN})
                );
                let receipt: Value =
                    serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap())
                        .unwrap();
                assert_eq!(receipt["id"], "mrg_1");
            }
            if let Some(first) = previous.replace(body.clone()) {
                assert_eq!(first, body);
            }
        }
    }
    send!(
        json!({"jsonrpc":"2.0","id":200,"method":"tools/call","params":{"name":"anki_manage",
        "arguments":{"action":"undo","id":"mrg_1"}}})
    );
    let reply = receive!();
    let receipt: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["undone"], true);
    let (method, uri, h, body) = requests.recv().await.unwrap();
    assert_eq!(method, Method::POST);
    assert_eq!(uri.path(), "/api/1.0/maintenance/undo");
    assert_eq!(body, json!({"id":"mrg_1"}));
    assert!(!h.contains_key("if-match") && !h.contains_key("idempotency-key"));
    send!(
        json!({"jsonrpc":"2.0","id":201,"method":"tools/call","params":{"name":"anki_manage",
        "arguments":{"action":"merge","source":"b","source_revision":2,"id":"a","revision":1,
        "preview":false,"preview_token":"stale","content":"merged",
        "idempotency_key":"860de8a3-b47a-486f-b700-69070ed897fa"}}})
    );
    let reply = receive!();
    assert_eq!(reply["result"]["isError"], true);
    let error = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(error.contains("stale_preview") && error.contains("fresh merge preview"));
    assert_eq!(requests.recv().await.unwrap().3["preview_token"], "stale");
    assert!(requests.try_recv().is_err());
    write.shutdown().await.unwrap();
    service.await.unwrap();
    fake.abort();
}
