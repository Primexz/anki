use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    env, fs,
    io::Write,
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn isolated_command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anki-full"));
    command
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", dir)
        .env("ANKI_HOME", dir.join("home"))
        .current_dir(dir);
    command
}

fn cli(dir: &Path) -> Command {
    let mut command = isolated_command(dir);
    command.arg("--json");
    command
}

fn invoke(dir: &Path, args: &[&str], input: &str, success: bool) -> Result<Value> {
    let mut child = cli(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input.as_bytes())?;
    let out = child.wait_with_output()?;
    ensure!(
        out.status.success() == success,
        "unexpected exit from {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(if success {
        &out.stdout
    } else {
        &out.stderr
    })?)
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(dir: &Path) -> Result<Server> {
    let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    fs::write(
        dir.join("home/config.toml"),
        format!(
            "[server]\nbind='{addr}'\n[client]\nurl='http://{addr}'\n[backup]\nenabled=false\n"
        ),
    )?;
    start_server(dir, addr, false)
}

fn start_server(dir: &Path, addr: SocketAddr, explicit: bool) -> Result<Server> {
    let mut command = cli(dir);
    command.env("RUST_LOG", "warn").arg("serve");
    if explicit {
        command.arg("--bind").arg(addr.to_string());
    }
    let mut server = Server(command.spawn()?);
    let start = Instant::now();
    while TcpStream::connect(addr).is_err() {
        ensure!(
            server.0.try_wait()?.is_none() && start.elapsed() < Duration::from_secs(10),
            "server failed to start"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(server)
}

#[test]
fn serve_ignores_invalid_client_limits_with_and_without_bind() -> Result<()> {
    for (explicit, invalid) in [
        (false, "[mcp]\ndefault_limit=101"),
        (true, "[hooks]\nsession_budget=-1"),
    ] {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        invoke(dir, &["init"], "", true)?;
        let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let configured = if explicit {
            "127.0.0.1:0".to_string()
        } else {
            addr.to_string()
        };
        fs::write(
            dir.join("home/config.toml"),
            format!(
                "[server]\nbind='{configured}'\n[client]\nurl='http://{addr}'\n[backup]\nenabled=false\n{invalid}\n"
            ),
        )?;
        let _server = start_server(dir, addr, explicit)?;
        let error = invoke(dir, &["doctor"], "", false)?;
        assert!(
            error["error"]["message"]
                .as_str()
                .unwrap()
                .contains(if explicit {
                    "invalid"
                } else {
                    "mcp.default_limit"
                })
        );
    }
    Ok(())
}

#[test]
fn isolated_configuration() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let out = cli(dir)
        .env("ANKI_HOME", "relative")
        .env("ANKI_TOKEN", "fake")
        .arg("status")
        .output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr)?.contains("absolute"));
    invoke(dir, &["bootstrap"], "", true)?;
    let owner = fs::read(dir.join("home/owner.token"))?;
    let config = dir.join("home/config.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(config.metadata()?.permissions().mode() & 0o777, 0o600);
    }
    let defaults: toml::Value = toml::from_str(&fs::read_to_string(&config)?)?;
    assert!(defaults.get("embeddings").is_none());
    assert_eq!(defaults["search"]["default_limit"].as_integer(), Some(5));
    assert_eq!(
        defaults["search"]["default_token_budget"].as_integer(),
        Some(500)
    );
    assert_eq!(defaults["hooks"]["session_budget"].as_integer(), Some(1000));
    assert_eq!(defaults["hooks"]["prompt_budget"].as_integer(), Some(500));
    assert_eq!(defaults["mcp"]["default_budget"].as_integer(), Some(2000));
    assert_eq!(defaults["mcp"]["max_budget"].as_integer(), Some(16000));
    assert_eq!(defaults["mcp"]["default_limit"].as_integer(), Some(10));
    assert_eq!(defaults["maintenance"]["enabled"].as_bool(), Some(false));
    let llm = &defaults["maintenance"]["llm"];
    assert!(matches!(llm["api_key"].as_str(), Some("")));
    assert!(llm.get("api_key_env").is_none());
    assert_eq!(
        defaults["maintenance"]["limits"]["daily_requests"].as_integer(),
        Some(100)
    );
    assert_eq!(defaults["backup"]["retention_weeks"].as_integer(), Some(12));
    let custom = "[hooks]\ntimeout_ms=100\n";
    fs::write(&config, custom)?;
    invoke(dir, &["init"], "", true)?;
    assert_eq!(fs::read_to_string(config)?, custom);
    assert_eq!(fs::read(dir.join("home/owner.token"))?, owner);
    let error = invoke(dir, &["mcp"], "", false)?;
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("agent.token")
    );
    assert!(!error.to_string().contains(String::from_utf8(owner)?.trim()));
    Ok(())
}

#[test]
fn server_roundtrip() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let ok = |args: &[&str]| invoke(dir, args, "", true);
    let fail = |args: &[&str]| invoke(dir, args, "", false);
    ok(&["init"])?;
    let server = serve(dir)?;
    let project = ok(&["project", "init", "checkout"])?;
    let binding = dir.join(".anki.toml");
    let original = fs::read(&binding)?;
    fail(&["project", "init", "second"])?;
    fail(&["project", "use", "checkout"])?;
    assert_eq!(fs::read(&binding)?, original);
    assert_eq!(
        ok(&["project", "list"])?["projects"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let agent = ok(&["token", "create", "tests", "--save"])?;
    assert!(agent.get("token").is_none());
    let saved = dir.join("home/agent.token");
    let credential = fs::read(&saved)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(saved.metadata()?.permissions().mode() & 0o777, 0o600);
    }
    fail(&["token", "create", "tests", "--save"])?;
    assert_eq!(fs::read(&saved)?, credential);
    assert_eq!(
        ok(&["token", "list"])?["credentials"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let doctor = ok(&["doctor"])?;
    assert_eq!(doctor["agent_configured"], true);
    assert_eq!(doctor["budgets"]["mcp"]["default_limit"], 10);
    // A remote client has its own budget overrides and only an agent token.
    let remote = tempfile::tempdir()?;
    let home = remote.path().join("home");
    fs::create_dir(&home)?;
    fs::copy(&saved, home.join("agent.token"))?;
    let config = fs::read_to_string(dir.join("home/config.toml"))?;
    fs::write(
        home.join("config.toml"),
        format!(
            "{config}\n[hooks]\nsession_budget=700\nprompt_budget=0\n[mcp]\ndefault_budget=3000\nmax_budget=8000\ndefault_limit=13"
        ),
    )?;
    let output = isolated_command(remote.path())
        .args(["hooks", "doctor"])
        .output()?;
    ensure!(output.status.success(), "agent-only hooks doctor failed");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["agent_connected"], true);
    assert_eq!(
        report["budgets"],
        serde_json::json!({
            "hooks":{"session_budget":700,"prompt_budget":0},
            "mcp":{"default_budget":3000,"max_budget":8000,"default_limit":13}
        })
    );
    assert_eq!(ok(&["maintenance", "status"])?["state"], "disabled");
    let record = invoke(
        dir,
        &["remember", "--title", "Lemonade", "--tag", "a,b", "--stdin"],
        "# Steps\nLemons\n## More\nWater\n# Next\nSugar",
        true,
    )?;
    let id = record["id"].as_str().unwrap();
    assert_eq!(record["project_id"], project["id"]);
    assert_eq!(
        ok(&["section", id, "  sTePs "])?["content"],
        "# Steps\nLemons\n## More\nWater\n"
    );
    assert_eq!(
        fail(&["section", id, "Missing"])?["error"]["message"],
        "section not found"
    );
    assert_eq!(ok(&["search", "Lemonade"])?["results"][0]["id"], id);
    assert_eq!(
        ok(&["list", "--limit", "1", "--tag", "a"])?["memories"][0]["id"],
        id
    );
    assert_eq!(
        ok(&["recall", "--shared", "Lemonade"])?["results"],
        serde_json::json!([])
    );
    ensure!(
        Command::new("git")
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("HOME", dir)
            .current_dir(dir)
            .args(["init", "-q", "-b", "feat/reference-test"])
            .status()?
            .success()
    );
    let source = dir.join("source.rs");
    fs::write(&source, "fn citrus() { /* private text */ }")?;
    let edited = ok(&[
        "edit",
        id,
        "--revision",
        "1",
        "--file",
        "source.rs",
        "--symbol",
        "citrus",
        "--branch",
        "current",
    ])?;
    assert_eq!(edited["references"][0]["branch"], "feat/reference-test");
    assert!(!edited.to_string().contains("private text"));
    assert_eq!(ok(&["verify", id])?["stale"], 0);
    fs::write(&source, "fn other() {}")?;
    assert_eq!(ok(&["verify", id])?["stale"], 1);
    assert_eq!(
        fail(&["edit", id, "--revision", "1", "--title", "old"])?["error"]["code"],
        "revision_conflict"
    );
    ok(&["archive", id])?;
    ok(&["restore", id, "--from", "1"])?;
    assert_eq!(
        ok(&["history", id])?["revisions"].as_array().unwrap().len(),
        4
    );
    let older = ok(&["history", id, "--before", "3", "--limit", "1"])?;
    assert_eq!(older["revisions"].as_array().unwrap().len(), 1);
    assert_eq!(older["revisions"][0]["revision"], 2);
    assert_eq!(
        fail(&["history", "--before", "3"])?["error"]["code"],
        "usage"
    );
    let second = ok(&["remember", "Next recipe"])?;
    let other = second["id"].as_str().unwrap();
    ok(&["link", id, other])?;
    assert_eq!(ok(&["neighbors", id])?["edges"][0]["target"], other);
    ok(&["unlink", id, other])?;
    let mut review = vec![
        "review",
        "--project",
        project["id"].as_str().unwrap(),
        "--reason",
        "orphan",
        "--limit",
        "1",
    ];
    let first = ok(&review)?;
    assert_eq!(first["candidates"][0]["reason"], "orphan");
    assert_eq!(first["next_offset"], 1);
    review.extend(["--offset", "1"]);
    let last = ok(&review)?;
    assert_ne!(first["candidates"][0]["id"], last["candidates"][0]["id"]);
    assert_eq!(last["candidates"][0]["reason"], "orphan");
    assert!(last.get("next_offset").is_none());
    assert_eq!(
        fail(&["merge", id, other, "--apply"])?["error"]["code"],
        "usage"
    );
    assert_eq!(
        fail(&["merge", id, other, "--apply", "--target-revision", "1"])?["error"]["code"],
        "usage"
    );
    let preview = ok(&["merge", id, other])?;
    assert_eq!(preview["preview"], true);
    let source_rev = preview["source_revision"].to_string();
    let target_rev = preview["target_revision"].to_string();
    let token = preview["preview_token"].as_str().unwrap();
    assert!(!token.is_empty());
    let mut args = vec![
        "merge",
        id,
        other,
        "--apply",
        "--source-revision",
        &source_rev,
        "--target-revision",
        &target_rev,
    ];
    assert_eq!(fail(&args)?["error"]["code"], "usage");
    args.extend(["--preview-token", token]);
    let mut different_content = args.clone();
    different_content.extend(["--content", "Modified since preview"]);
    assert_eq!(fail(&different_content)?["error"]["code"], "stale_preview");
    ok(&["link", id, other])?;
    assert_eq!(ok(&["get", id])?["revision"], preview["source_revision"]);
    assert_eq!(ok(&["get", other])?["revision"], preview["target_revision"]);
    assert_eq!(fail(&args)?["error"]["code"], "stale_preview");
    ok(&["unlink", id, other])?;
    let preview = ok(&["merge", id, other, "--content", "Reviewed recipe"])?;
    assert_ne!(preview["preview_token"], token);
    let apply = [
        "merge",
        id,
        other,
        "--apply",
        "--preview-token",
        preview["preview_token"].as_str().unwrap(),
        "--content",
        "Reviewed recipe",
        "--source-revision",
        &source_rev,
        "--target-revision",
        &target_rev,
        "--idempotency-key",
        "e342101f-2613-4bed-96b5-c142ea99d8d1",
    ];
    let merged = ok(&apply)?;
    assert_eq!(merged, ok(&apply)?);
    ok(&["undo", merged["id"].as_str().unwrap()])?;
    let preview = ok(&["merge", id, other])?;
    ok(&["link", id, other, "--relation", "supersedes"])?;
    assert_eq!(ok(&["get", other])?["status"], "superseded");
    ok(&["unlink", id, other, "--relation", "supersedes"])?;
    assert_eq!(ok(&["get", other])?["status"], "active");
    let stale = fail(&[
        "merge",
        id,
        other,
        "--apply",
        "--preview-token",
        preview["preview_token"].as_str().unwrap(),
        "--source-revision",
        &preview["source_revision"].to_string(),
        "--target-revision",
        &preview["target_revision"].to_string(),
    ])?;
    assert_eq!(stale["error"]["code"], "stale_preview");
    ok(&["reindex"])?;
    ok(&["embeddings", "status"])?;
    ok(&["token", "revoke", agent["id"].as_str().unwrap()])?;
    ok(&["export", "archive.json"])?;
    fail(&["export", "archive.json"])?;
    let backup = ok(&["backup", "create"])?;
    let path = backup["path"].as_str().unwrap();
    ok(&["backup", "verify", path])?;
    fail(&["backup", "restore", path])?;
    drop(server);
    ok(&["backup", "restore", path])?;
    let destination = tempfile::tempdir()?;
    let other_home = destination.path();
    invoke(other_home, &["init"], "", true)?;
    let _import_server = serve(other_home)?;
    let imported = invoke(
        other_home,
        &["import"],
        &fs::read_to_string(dir.join("archive.json"))?,
        true,
    )?;
    assert_eq!(imported["imported"], 2);
    invoke(other_home, &["project", "use", "checkout"], "", true)?;
    assert_eq!(
        invoke(other_home, &["list"], "", true)?["memories"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    Ok(())
}

#[test]
fn maintenance_owner_routes_and_local_budgets() -> Result<()> {
    use std::io::{BufRead, BufReader, Read};
    let temp = tempfile::tempdir()?;
    let dir = temp.path();
    fs::create_dir(dir.join("home"))?;
    fs::write(
        dir.join("home/config.toml"),
        "[hooks]\nsession_budget=300\nprompt_budget=0\n[mcp]\ndefault_budget=3000\nmax_budget=8000\ndefault_limit=13",
    )?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let actions = [
        "status",
        "test",
        "run",
        "pause",
        "resume",
        "reorganize",
        "doctor",
    ];
    let server = std::thread::spawn(move || -> Result<()> {
        for action in actions {
            let (mut stream, _) = listener.accept()?;
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                ensure!(reader.read_line(&mut headers)? > 0);
            }
            ensure!(
                headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer fixture\r\n")
            );
            let target = match action {
                "doctor" => "GET /api/1.0/status".to_string(),
                "status" => "GET /api/1.0/admin/maintenance".to_string(),
                _ => {
                    let mut body = [0; 2];
                    reader.read_exact(&mut body)?;
                    assert_eq!(&body, b"{}");
                    format!("POST /api/1.0/admin/maintenance/{action}")
                }
            };
            assert!(headers.starts_with(&format!("{target} HTTP/")));
            let response = serde_json::json!({"api_version":"1.0","action":action}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
                response.len()
            )?;
        }
        Ok(())
    });
    for action in actions {
        let mut command = cli(dir);
        command.env("ANKI_URL", &url).env("ANKI_TOKEN", "fixture");
        if action != "doctor" {
            command.arg("maintenance");
        }
        let output = command.arg(action).output()?;
        ensure!(output.status.success(), "failed {action}");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        if action == "doctor" {
            assert_eq!(
                result["budgets"],
                serde_json::json!({
                    "hooks":{"session_budget":300,"prompt_budget":0},
                    "mcp":{"default_budget":3000,"max_budget":8000,"default_limit":13}
                })
            );
        } else {
            assert_eq!(result["action"], action);
        }
    }
    server.join().unwrap()?;
    assert_eq!(
        invoke(dir, &["maintenance", "claim"], "", false)?["error"]["code"],
        "usage"
    );
    Ok(())
}
