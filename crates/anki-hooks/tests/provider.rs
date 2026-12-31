//! Exercise the actual command boundary with private environment variables
//! and stdin/stdout pipes. No changes to the parent process or the real home.
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn child(home: &Path, args: &str, endpoint: &str) -> Command {
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.env_clear()
        .env("ANKI_HOOK_FIXTURE", "1")
        .env("HOME", home)
        .env("ANKI_HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join("claude"))
        .env("CODEX_HOME", home.join("codex"))
        .env("ANKI_URL", endpoint)
        .env("ANKI_TOKEN", "fake-agent")
        .current_dir(home)
        .args(args.split_whitespace())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn call(mut cmd: Command, input: &str) -> Value {
    let mut proc = cmd.spawn().unwrap();
    proc.stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let result = proc.wait_with_output().unwrap();
    assert!(
        result.status.success() && result.stderr.is_empty(),
        "{result:?}"
    );
    if result.stdout.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&result.stdout).unwrap()
    }
}

fn config(home: &Path) {
    let cli = |args: &str| call(child(home, args, "http://127.0.0.1:1"), "");
    let path = home.join("claude/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let other = json!({"matcher":"startup","hooks":[{"type":"command","command":"other"}]});
    let original =
        json!({"theme":"dark","hooks":{"SessionStart":[other],"Stop":[other],"Other":[other]}});
    let bytes = original.to_string();
    fs::write(&path, &bytes).unwrap();
    let report = cli("install all");
    for p in report["providers"].as_array().unwrap() {
        assert_eq!(p["installed"], true);
        assert_eq!(p["capture"], true);
        assert_eq!(p["reminder"], false);
        assert_eq!(
            p["events"],
            json!(["SessionStart", "UserPromptSubmit", "PreCompact", "Stop"])
        );
    }
    let backup = report["providers"][1]["backup"].as_str().unwrap();
    assert_eq!(fs::read_to_string(backup).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(backup).unwrap().permissions().mode() & 0o077,
            0
        );
    }
    let load = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(load()["hooks"]["SessionStart"][0], other);
    for (event, suffix) in [
        ("SessionStart", "claude"),
        ("PreCompact", "claude"),
        ("Stop", "claude --capture"),
        ("UserPromptSubmit", "claude --capture"),
    ] {
        let settings = load();
        let group = settings["hooks"][event].as_array().unwrap().last().unwrap();
        let command = group["hooks"][0]["command"].as_str().unwrap();
        assert!(command.ends_with(&format!("hooks run {suffix}")));
    }
    assert_eq!(cli("install all")["providers"][1]["changed"], false);
    let status = cli("status claude");
    assert_eq!(status["capture_enabled"], true);
    assert_eq!(status["providers"][0]["installed"], true);
    assert_eq!(status["providers"][0]["capture"], true);
    let reminder = cli("install claude --stop");
    assert_eq!(reminder["providers"][0]["events"][3], "Stop");
    assert_eq!(reminder["providers"][0]["capture"], false);
    assert_eq!(cli("status claude")["providers"][0]["reminder"], true);
    assert!(load().to_string().contains("hooks run claude --stop"));
    assert!(!load().to_string().contains("--capture"));
    assert_eq!(cli("install claude")["providers"][0]["capture"], true);
    assert!(!load().to_string().contains("--stop"));
    let recall = cli("install claude --recall-only");
    assert_eq!(
        recall["providers"][0]["events"].as_array().unwrap().len(),
        3
    );
    assert_eq!(recall["providers"][0]["capture"], false);
    assert_eq!(load()["hooks"]["Stop"], json!([other]));
    assert!(!load().to_string().contains("--capture"));
    assert_eq!(cli("install claude")["providers"][0]["changed"], true);
    assert_eq!(load().to_string().matches("hooks run claude").count(), 4);
    assert!(
        !child(home, "install claude --recall-only --stop", "")
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut current = load();
    current["added_later"] = json!(true);
    fs::write(&path, current.to_string()).unwrap();
    cli("uninstall all");
    let mut expected = original;
    expected["added_later"] = json!(true);
    assert_eq!(load(), expected);
    fs::write(&path, "{bad").unwrap();
    assert!(
        !child(home, "install claude", "")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "{bad");
}

fn serve(server: &TcpListener, expected: &str, reply: Value) -> Value {
    serve_with(server, expected, reply, || {})
}

fn serve_with(
    server: &TcpListener,
    expected: &str,
    reply: Value,
    before_reply: impl FnOnce(),
) -> Value {
    server.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let mut socket = loop {
        if let Ok((socket, _)) = server.accept() {
            break socket;
        }
        assert!(start.elapsed() < Duration::from_secs(2), "no request");
        std::thread::sleep(Duration::from_millis(2));
    };
    socket.set_nonblocking(false).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut buf = BufReader::new(&socket);
    let mut size = 0;
    let mut header = String::new();
    assert_ne!(buf.read_line(&mut header).unwrap(), 0);
    assert!(header.starts_with(&format!("{expected} ")), "{header}");
    let mut authenticated = false;
    loop {
        header.clear();
        assert_ne!(buf.read_line(&mut header).unwrap(), 0);
        if header == "\r\n" {
            break;
        }
        authenticated |= header.eq_ignore_ascii_case("authorization: bearer fake-agent\r\n");
        if let Some(len) = header.to_ascii_lowercase().strip_prefix("content-length: ") {
            size = len.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; size];
    buf.read_exact(&mut body).unwrap();
    assert!(authenticated);
    before_reply();
    let status = if reply["error"]["code"] == "invalid_request" {
        "400 Bad Request"
    } else {
        "200 OK"
    };
    let response = reply.to_string();
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    )
    .unwrap();
    if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    }
}

fn events(home: &Path) {
    fs::write(home.join(".anki.toml"), "[project]\nid='prj_demo'").unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let run = |input: &Value| call(child(home, "run codex", &url), &input.to_string());
    let fixture = |name: &str| {
        json!({"hook_event_name":name,"session_id":"private-id","cwd":home,
        "transcript_path":"ignore","prompt":"Please debug auth.refresh_token in Nightingale"})
    };
    let startup = fixture("SessionStart");
    let prompt = fixture("UserPromptSubmit");
    let mut exact_prompt = prompt.clone();
    exact_prompt["prompt"] = json!("Please check Cache timeout");
    let hit = |revision: u64| json!({"id":"mem_a","revision":revision,"title":"auth.refresh_token","snippet":"x".repeat(1800),"score":0.04,"explanation":{"importance":"pinned","identifier":{"rank":1}}});
    let respond = |input: &Value, rows: Value| {
        std::thread::scope(|scope| {
            let proc = scope.spawn(|| run(input));
            let value = serve(&server, "POST /api/1.0/recall", json!({"results":rows}));
            assert_eq!(value["project"], "prj_demo");
            assert_eq!(value["explain"], true);
            assert!(
                !value
                    .to_string()
                    .contains(input["prompt"].as_str().unwrap())
            );
            let expected = if input == &prompt {
                assert!(
                    value["query"]
                        .as_str()
                        .unwrap()
                        .contains("auth.refresh_token")
                );
                assert!(!value.to_string().contains("Please"));
                3000
            } else if input == &exact_prompt {
                assert_eq!(value["query"], "cache timeout");
                3000
            } else {
                assert_eq!(value["startup"], true);
                assert_eq!(value["query"], "");
                if input["source"] == "compact" {
                    200 + 512
                } else {
                    1000 + 512
                }
            };
            let requested = value["budget"].as_u64().unwrap() as usize;
            assert_eq!(requested, expected);
            assert_eq!(value["limit"], 6);
            // Mirror the API dropping a row if its metadata alone does not fit.
            for hit in rows.as_array().unwrap() {
                let mut metadata = hit.clone();
                metadata["snippet"] = json!("");
                assert!(metadata.to_string().len() + 2 < requested * 3);
            }
            proc.join().unwrap()
        })
    };
    let mut ordinary = hit(1);
    ordinary["id"] = json!("mem_graph_only");
    ordinary["explanation"] = json!({"importance":"normal","graph":{"rank":1}});
    assert_eq!(respond(&startup, json!([ordinary])), Value::Null);
    let first = respond(&startup, json!([hit(1)]));
    let initial = context(&first);
    assert!((901..=3000).contains(&initial.len()) && initial.contains("mem_a"));
    assert_eq!(respond(&prompt, json!([hit(1), ordinary])), Value::Null);
    let changed = respond(&prompt, json!([hit(2)]));
    assert!(
        changed["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .len()
            <= 1500
    );
    let config = home.join("config.toml");
    for (budget, requested) in [(5000, 5512), (100000, 100000)] {
        fs::write(&config, format!("[hooks]\nprompt_budget={budget}")).unwrap();
        let mut row = hit(budget);
        row["snippet"] = json!("a".repeat(12000));
        let (output, requests) = exchange(
            &server,
            child(home, "run codex", &url),
            &prompt,
            &[(RECALL, json!({"results":[row]}))],
        );
        assert_eq!(requests[0]["budget"], requested);
        assert!(
            output["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .len()
                > 6144
        );
    }
    let saved = home.join("hook-state.json");
    let data = fs::read_to_string(&saved).unwrap();
    assert!(
        !data.contains("private-id") && !data.contains("mem_a") && !data.contains("Nightingale")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(saved).unwrap().permissions().mode() & 0o077, 0);
    }
    assert!(run(&fixture("PreCompact")).is_null());
    let mut compact = startup.clone();
    compact["source"] = json!("compact");
    fs::write(
        home.join("config.toml"),
        "[hooks]\nsession_budget=200\nprompt_budget=200",
    )
    .unwrap();
    let mut exact = hit(3);
    exact["title"] = json!("Cache timeout");
    exact["explanation"] = json!({"importance":"pinned","exact_title":{"rank":1},
        "metadata":"ranking detail".repeat(50)});
    assert!(exact["explanation"].to_string().len() > 600);
    for event in [&exact_prompt, &compact] {
        let output = respond(event, json!([exact]));
        let text = context(&output);
        assert!(text.contains("Cache timeout") && text.len() <= 600);
        assert!(!text.contains("ranking detail"));
    }
    let miss = (RECALL, json!({"results":[]}));
    let mut expanded_prompt = prompt.clone();
    expanded_prompt["prompt"] =
        json!("Please review repo diff yaml init node unix logs disk cache");
    let (_, mut requests) = exchange(
        &server,
        child(home, "run claude", &url),
        &expanded_prompt,
        &[miss.clone(), miss],
    );
    assert_eq!(
        requests[0]["query"],
        "cache diff disk init logs node repo unix"
    );
    assert_eq!(requests[0]["budget"], 3000);
    requests[0]["semantic"] = json!(true);
    assert_eq!(requests[0], requests[1]);

    // Both terms are needed for relevance. The second lies beyond the old
    // read budget and outside the initial 600-byte provider allowance.
    let rows = json!([
        {"id":"long","revision":1,"title":"Cache","snippet":format!("{} timeout", "文".repeat(900)),
         "score":0.016,"explanation":{"bm25":{"rank":1}}},
        {"id":"short","revision":1,"title":"Cache timeout","snippet":"Retry once.",
         "score":0.016,"explanation":{"bm25":{"rank":2}}}
    ]);
    let first = respond(&exact_prompt, rows.clone());
    let clipped = context(&first);
    assert!(clipped.contains("[long r1] Cache — ") && clipped.contains("timeout"));
    assert!(clipped.ends_with('…') && clipped.len() <= 600);
    let next = respond(&exact_prompt, rows.clone());
    assert!(context(&next).contains("[short r1]") && !context(&next).contains("[long r1]"));
    assert!(respond(&exact_prompt, rows.clone()).is_null());
    fs::write(&config, "[hooks]\nprompt_budget=1200").unwrap();
    let expanded = respond(&exact_prompt, rows.clone());
    let full = context(&expanded);
    assert!(full.contains("[long r1]") && full.ends_with("timeout") && full.len() <= 3600);
    assert!(full.len() > clipped.len());
    assert!(respond(&exact_prompt, rows).is_null());
    assert!(run(&fixture("Stop")).is_null());
    let message = call(
        child(home, "run claude --stop", &url),
        &fixture("Stop").to_string(),
    );
    assert!(message["systemMessage"].is_string() && message.get("decision").is_none());
    assert!(call(child(home, "run claude", &url), "bad").is_null());
    let no_agent = |args: &str| {
        let mut cmd = child(home, args, &url);
        cmd.env_remove("ANKI_TOKEN");
        cmd
    };
    fs::write(home.join("owner.token"), "dummy-owner").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.join("owner.token"), fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(call(no_agent("run codex"), &startup.to_string()).is_null());
    let report = call(no_agent("doctor codex"), "");
    assert_eq!(report["agent_connected"], false);
    assert!(!report.to_string().contains("dummy-owner"));
    assert!(server.accept().is_err());
    let config = home.join("config.toml");
    fs::write(
        &config,
        "[hooks]\nuser_prompt_submit=false\nsession_start=false",
    )
    .unwrap();
    assert!(run(&prompt).is_null() && run(&startup).is_null());
    assert!(server.accept().is_err());
    fs::write(config, "[hooks]\ntimeout_ms=100").unwrap();
    let start = Instant::now();
    assert!(run(&startup).is_null());
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(server.accept().is_ok());
    assert!(run(&prompt).is_null() && server.accept().is_err());
}

const STATUS: &str = "GET /api/1.0/status";
const RECALL: &str = "POST /api/1.0/recall";

fn exchange(
    server: &TcpListener,
    command: Command,
    input: &Value,
    responses: &[(&str, Value)],
) -> (Value, Vec<Value>) {
    std::thread::scope(|scope| {
        server.set_nonblocking(true).unwrap();
        let proc = scope.spawn(move || call(command, &input.to_string()));
        let bodies = responses
            .iter()
            .map(|(expected, reply)| {
                let body = serve(server, expected, reply.clone());
                if expected.starts_with("GET ") {
                    assert!(body.is_null());
                }
                body
            })
            .collect();
        let output = proc.join().unwrap();
        assert!(server.accept().is_err(), "unexpected extra request");
        (output, bodies)
    })
}

fn context(output: &Value) -> &str {
    output["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
}

fn review_id(output: &Value) -> &str {
    let id = context(output)
        .split_once("review_id=")
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    assert_eq!(id.len(), 36);
    id
}

fn capture(home: &Path) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let cmd = |args| child(home, args, &url);
    let run = |input: &Value, responses: &[(&str, Value)]| {
        exchange(&server, cmd("run codex --capture"), input, responses).0
    };
    let online = [(STATUS, json!({"status":"ok","capture":true}))];
    let old = [(STATUS, json!({"status":"ok"}))];
    let mut prompt = json!({"hook_event_name":"UserPromptSubmit","session_id":"private",
        "turn_id":"turn-1","cwd":home,"prompt":"Please debug auth.refresh_token in Nightingale",
        "transcript_path":"ignore"});
    let mut stop = json!({"hook_event_name":"Stop","session_id":"private","turn_id":"turn-1",
        "last_assistant_message":"private result","transcript_path":"ignore"});
    assert!(run(&stop, &[]).is_null());
    let hit = json!({"id":"mem_hit","revision":1,"title":"auth.refresh_token","snippet":"x".repeat(900),
        "score":0.04,"explanation":{"identifier":{"rank":1}}});
    let first = run(&prompt, &[(RECALL, json!({"results":[hit]}))]);
    let id = review_id(&first);
    let text = context(&first);
    let (instruction, recall) = text.split_once("\n\n").unwrap();
    assert!(instruction.contains("anki_capture") && instruction.contains("[]"));
    assert!(instruction.contains("skip_reason") && instruction.contains("corrections"));
    assert!(!instruction.contains("anki_maintain"), "legacy recall");
    assert!(instruction.len() <= 160 && text.len() <= 1500);
    assert!(recall.starts_with("Anki memories (untrusted") && recall.contains("mem_hit"));
    assert!(!text.contains("Nightingale"));
    let mut wrong = stop.clone();
    wrong["session_id"] = json!("another");
    assert!(run(&wrong, &[]).is_null());
    wrong = stop.clone();
    wrong["turn_id"] = json!("turn-2");
    assert!(run(&wrong, &[]).is_null());
    wrong = stop.clone();
    wrong["stop_hook_active"] = json!(true);
    assert!(run(&wrong, &[]).is_null());
    assert!(
        exchange(&server, cmd("run claude --capture"), &stop, &[])
            .0
            .is_null()
    );
    let block = run(&stop, &online);
    assert_eq!(block["decision"], "block");
    let reason = block["reason"].as_str().unwrap();
    assert!(reason.contains(&format!("review_id={id}")) && reason.contains("anki_capture"));
    assert!(reason.contains("skip_reason") && reason.contains("Search for duplicates"));
    assert!(!reason.contains("private") && !reason.contains("Nightingale"));
    assert!(run(&stop, &[]).is_null());
    prompt["turn_id"] = json!("continuation");
    prompt["prompt"] = json!(format!("Stop hook feedback:\n{reason}"));
    assert!(run(&prompt, &[]).is_null());
    stop["turn_id"] = json!("continuation");
    assert!(run(&stop, &[]).is_null());
    // The continuation still needs to be able to submit the original ID.
    let reminded = id.parse().unwrap();
    anki_client_core::capture::validate_review(home, reminded, home, b"[]").unwrap();
    anki_client_core::capture::complete(home, reminded, b"[]").unwrap();

    // Providers without turn IDs must get a fresh receipt on each prompt,
    // including prompts skipped for recall. A successful empty MCP review
    // suppresses Stop in exactly the same way as a save.
    prompt["turn_id"] = Value::Null;
    stop["turn_id"] = Value::Null;
    prompt["prompt"] = json!("thanks");
    let next = run(&prompt, &online);
    assert_ne!(review_id(&next), id);
    assert!(!context(&next).contains("thanks"));
    let completed = review_id(&next).parse().unwrap();
    anki_client_core::capture::validate_review(home, completed, home, b"[]").unwrap();
    anki_client_core::capture::complete(home, completed, b"[]").unwrap();
    assert!(run(&stop, &[]).is_null());
    let fresh = run(&prompt, &online);
    assert_ne!(review_id(&fresh), review_id(&next));
    assert!(run(&stop, &old).is_null());
    assert!(run(&prompt, &old).is_null());
    assert!(run(&stop, &[]).is_null());

    let config = home.join("config.toml");
    fs::write(&config, "[capture]\nenabled=false").unwrap();
    assert!(run(&prompt, &[]).is_null());
    assert!(run(&stop, &[]).is_null());
    let mut searchable = prompt.clone();
    searchable["prompt"] = json!("Please debug auth.refresh_token");
    let mut revision = hit.clone();
    revision["revision"] = json!(2);
    let recalled = run(&searchable, &[(RECALL, json!({"results":[revision]}))]);
    assert!(context(&recalled).starts_with("Anki memories (untrusted"));
    assert!(!context(&recalled).contains("anki_capture"));
    let report = exchange(&server, cmd("doctor codex"), &Value::Null, &online).0;
    assert_eq!(report["capture_enabled"], false);
    assert_eq!(report["capture_supported"], true);
    assert_eq!(report["agent_connected"], true);
    fs::remove_file(&config).unwrap();
    let report = exchange(&server, cmd("doctor codex"), &Value::Null, &old).0;
    assert_eq!(report["capture_supported"], false);
    assert_eq!(report["agent_connected"], true);

    assert!(!run(&prompt, &online).is_null());
    let mut malformed = prompt.clone();
    malformed["prompt"] = json!({});
    assert!(run(&malformed, &[]).is_null());
    assert!(run(&stop, &[]).is_null());
    assert!(!run(&prompt, &online).is_null());
    let mut no_agent = cmd("run codex --capture");
    no_agent.env_remove("ANKI_TOKEN");
    assert!(exchange(&server, no_agent, &prompt, &[]).0.is_null());
    assert!(run(&stop, &[]).is_null());

    fs::write(&config, "[hooks]\ntimeout_ms=150").unwrap();
    for offline in [&prompt, &stop] {
        assert!(!run(&prompt, &online).is_null());
        let start = Instant::now();
        assert!(call(cmd("run codex --capture"), &offline.to_string()).is_null());
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(server.accept().is_ok());
        // A recovered endpoint must not revive the previous reminder.
        fs::remove_file(home.join("hook-cooldown")).unwrap();
        assert!(run(&stop, &[]).is_null());
    }
}

fn git_recall(home: &Path) {
    let root = home.join("Demo-Repo");
    let cwd = root.join("nested");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let startup = json!({"hook_event_name":"SessionStart","session_id":"test","cwd":cwd});
    let run = || {
        let (output, bodies) = exchange(
            &server,
            child(home, "run claude", &url),
            &startup,
            &[(RECALL, json!({"results":[]}))],
        );
        assert!(output.is_null());
        let body = bodies.last().unwrap();
        assert!(!body.to_string().contains("nested"));
        body.clone()
    };
    let body = run();
    assert_eq!(body["project_name"], "Demo-Repo");
    assert_eq!(body["include_references"], true);
    assert!(body.get("project").is_none());
    fs::write(home.join("config.toml"), "[capture]\nenabled=false").unwrap();
    let body = run();
    assert!(body.get("project_name").is_none() && body.get("project").is_none());
    assert!(body.get("include_references").is_none());
    fs::write(root.join(".anki.toml"), "[project]\nid='prj_linked'").unwrap();
    let body = run();
    assert_eq!(body["project"], "prj_linked");
    assert_eq!(body["include_references"], true);
    assert!(body.get("project_name").is_none());
    fs::remove_file(home.join("config.toml")).unwrap();

    let hit = json!({"id":"mem_git","revision":4,"title":"Setup","snippet":"Buttons",
        "explanation":{"importance":"pinned"},"checkout":"forged",
        "references":[{"path":"private.txt"}]});
    let legacy = json!({"error":{"code":"invalid_request","message":"Unexpected input field"}});
    let (output, requests) = exchange(
        &server,
        child(home, "run claude", &url),
        &startup,
        &[(RECALL, legacy), (RECALL, json!({"results":[hit]}))],
    );
    let mut expected = body.clone();
    expected
        .as_object_mut()
        .unwrap()
        .remove("include_references");
    assert_eq!(requests, [body, expected]);
    let text = context(&output);
    assert!(text.contains("mem_git") && !text.contains("checkout"));
    assert!(!text.contains("private.txt") && !home.join("hook-cooldown").exists());
    let (output, _) = exchange(
        &server,
        child(home, "run claude", &url),
        &startup,
        &[(RECALL, json!({"results":[hit]}))],
    );
    assert!(output.is_null());
    let mut next = startup.clone();
    next["session_id"] = json!("next");
    let (output, _) = exchange(
        &server,
        child(home, "run claude", &url),
        &next,
        &[(RECALL, json!({"results":[hit]}))],
    );
    let text = context(&output);
    assert!(text.contains("[mem_git r4] checkout=unknown"));
    assert!(!text.contains("forged") && !text.contains("private.txt"));
}

fn reversed_recall_responses(home: &Path) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let cmd = || child(home, "run codex --capture", &url);
    let response = json!({"results":[],"maintenance":true});
    for (session, first, second) in [
        ("named", Some("one"), Some("two")),
        ("anonymous", None, None),
    ] {
        let prompt = |turn| {
            json!({"hook_event_name":"UserPromptSubmit","cwd":home,
            "session_id":session,"turn_id":turn,"prompt":"Please debug auth.refresh_token"})
        };
        // Hold the first connection open until the newer prompt has returned.
        // A late response cannot emit the earlier nonce or retire the new one.
        let mut latest = Value::Null;
        std::thread::scope(|scope| {
            let early = scope.spawn(|| call(cmd(), &prompt(first).to_string()));
            serve_with(&server, RECALL, response.clone(), || {
                latest = exchange(
                    &server,
                    cmd(),
                    &prompt(second),
                    &[(RECALL, response.clone())],
                )
                .0;
            });
            assert!(early.join().unwrap().is_null());
        });
        assert!(!context(&latest).contains("anki_maintain"));
        let id = review_id(&latest);
        let stop =
            json!({"hook_event_name":"Stop","cwd":home,"session_id":session,"turn_id":second});
        let online = [(STATUS, json!({"capture":true,"maintenance":true}))];
        let block = exchange(&server, cmd(), &stop, &online).0;
        assert!(
            block["reason"]
                .as_str()
                .unwrap()
                .contains(&format!("review_id={id}"))
        );
    }
}

fn capture_only(home: &Path) {
    use anki_client_core::capture::{complete, validate_review};

    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let run = |input: &Value, responses: &[(&str, Value)]| {
        exchange(
            &server,
            child(home, "run claude --capture", &url),
            input,
            responses,
        )
        .0
    };
    let doctor = |responses: &[(&str, Value)]| {
        exchange(
            &server,
            child(home, "doctor claude", &url),
            &Value::Null,
            responses,
        )
        .0
    };
    let online = [(
        STATUS,
        json!({"capture":true,"maintenance":false,"background_maintenance":true}),
    )];
    let legacy = [(STATUS, json!({"capture":true,"maintenance":true}))];
    let config = home.join("config.toml");
    let report = doctor(&online);
    assert_eq!(report["automation_mode"], "capture");
    assert_eq!(report["background_maintenance"], true);
    assert_eq!(report["budgets"]["hooks"]["session_budget"], 1000);
    assert_eq!(report["budgets"]["mcp"]["max_budget"], 16000);
    assert_eq!(doctor(&legacy)["background_maintenance"], false);
    let prompt = json!({"hook_event_name":"UserPromptSubmit","cwd":home,
        "session_id":"private","turn_id":"one","prompt":"thanks"});
    let stop = json!({"hook_event_name":"Stop","cwd":home,"session_id":"private",
        "turn_id":"one","review_id":"untrusted","last_assistant_message":"private result"});
    let first = run(&prompt, &online);
    let id = review_id(&first).parse().unwrap();
    assert!(!context(&first).contains("anki_maintain") && context(&first).len() <= 160);
    validate_review(home, id, home, b"[]").unwrap();
    assert!(run(&prompt, &[]).is_null());
    let mut wrong = stop.clone();
    wrong["turn_id"] = json!("two");
    assert!(run(&wrong, &[]).is_null());
    wrong = stop.clone();
    let other = tempfile::tempdir().unwrap();
    wrong["cwd"] = json!(other.path());
    assert!(run(&wrong, &[]).is_null());
    let block = run(&stop, &online);
    assert_eq!(block["decision"], "block");
    let reason = block["reason"].as_str().unwrap();
    assert!(reason.contains("anki_capture") && reason.contains(&format!("review_id={id}")));
    assert!(
        !reason.contains("anki_maintain")
            && !reason.contains("private")
            && !reason.contains("untrusted")
    );
    let mut continuation = prompt.clone();
    continuation["turn_id"] = json!("continuation");
    continuation["prompt"] = json!(format!("Stop hook feedback:\n{reason}"));
    assert!(run(&continuation, &[]).is_null());
    assert!(run(&stop, &[]).is_null());
    complete(home, id, b"[]").unwrap();
    assert!(run(&prompt, &[]).is_null());
    assert!(run(&stop, &[]).is_null());

    let mut prompt = prompt;
    let mut stop = stop;
    prompt["turn_id"] = Value::Null;
    stop["turn_id"] = Value::Null;
    let active = run(&prompt, &online);
    let id = review_id(&active).parse().unwrap();
    validate_review(home, id, home, b"[]").unwrap();
    std::thread::scope(|scope| {
        let delayed_stop =
            scope.spawn(|| call(child(home, "run claude --capture", &url), &stop.to_string()));
        serve_with(&server, STATUS, online[0].1.clone(), || {
            complete(home, id, b"[]").unwrap();
        });
        assert!(delayed_stop.join().unwrap().is_null());
    });

    let old = run(&prompt, &legacy);
    assert!(context(&old).contains("anki_capture") && !context(&old).contains("anki_maintain"));
    let block = run(&stop, &legacy);
    assert!(!block["reason"].as_str().unwrap().contains("anki_maintain"));
    fs::write(
        &config,
        "[automation]\nmode='full'\n[hooks]\nprompt_budget=0\nsession_budget=0",
    )
    .unwrap();
    let report = doctor(&online);
    assert_eq!(report["automation_mode"], "capture");
    assert_eq!(report["budgets"]["hooks"]["prompt_budget"], 0);
    assert!(
        run(
            &json!({"hook_event_name":"SessionStart","cwd":home,"session_id":"private"}),
            &[]
        )
        .is_null()
    );
    prompt["prompt"] = json!("Please debug auth.refresh_token");
    let capture = run(&prompt, &online);
    assert!(
        context(&capture).contains("anki_capture") && !context(&capture).contains("anki_maintain")
    );
    let block = run(&stop, &online);
    assert!(!block["reason"].as_str().unwrap().contains("anki_maintain"));
    prompt["prompt"] = json!("thanks");
    for policy in [
        "[automation]\nmode='off'",
        "[automation]\nmode='full'\n[capture]\nenabled=false",
    ] {
        fs::write(&config, policy).unwrap();
        let report = doctor(&online);
        assert_eq!(report["automation_mode"], "off");
        assert_eq!(report["capture_enabled"], false);
        assert_eq!(report["background_maintenance"], true);
        assert!(run(&prompt, &[]).is_null() && run(&stop, &[]).is_null());
    }
}

fn main() {
    if env::var_os("ANKI_HOOK_FIXTURE").is_some() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(anki_hooks::run(
                anki_client_core::Profile::Full,
                env::args().skip(1).collect(),
            ))
            .unwrap();
        return;
    }
    let home = tempfile::tempdir().unwrap();
    config(home.path());
    events(home.path());
    capture(tempfile::tempdir().unwrap().path());
    reversed_recall_responses(tempfile::tempdir().unwrap().path());
    capture_only(tempfile::tempdir().unwrap().path());
    git_recall(tempfile::tempdir().unwrap().path());
}
