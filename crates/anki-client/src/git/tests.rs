use super::*;
use std::{env, fs, process::Command};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "fixture git command failed: {}",
        args[0]
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[cfg(unix)]
fn fixture() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q", "-b", "main"]);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn start() {}").unwrap();
    git(root, &["add", "--", "src/main.rs"]);
    git(root, &["commit", "-qm", "fixture"]);
    tmp
}

#[cfg(unix)]
fn reference(path: &str) -> Reference {
    serde_json::from_value(json!({"path":path})).unwrap()
}

#[cfg(unix)]
fn check(cwd: &Path, r: &Reference) -> Value {
    let mut body = json!({"results":[{"references":[r]}]});
    annotate(cwd, &mut body, Instant::now() + AUTOMATIC);
    assert!(body["results"][0].get("references").is_none());
    body["results"][0]["checkout"].take()
}

#[test]
fn strips_even_on_failure_or_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    for deadline in [Instant::now(), Instant::now() + AUTOMATIC] {
        let mut body = json!({"results":[{"references":[{"path":"file"}]},
            {"references":[],"checkout":"matches"},{"checkout":"matches"},{"references":"invalid"}]});
        annotate(tmp.path(), &mut body, deadline);
        assert_eq!(
            body,
            json!({"results":[{"checkout":"unknown"},{},{},{"checkout":"unknown"}]})
        );
    }
}

#[cfg(unix)]
#[test]
fn tracked_from_subdirectory_and_soft_ranking() {
    let tmp = fixture();
    let cwd = tmp.path().join("src");
    let mut r = reference("src/main.rs");
    r.symbol = Some("start".into());
    enrich(&cwd, std::slice::from_mut(&mut r));
    assert_eq!(r.commit, Some(git(tmp.path(), &["rev-parse", "HEAD"])));
    assert_eq!(r.branch.as_deref(), Some("main"));
    assert_eq!(r.hash.as_deref().unwrap().len(), 64);
    assert_eq!(check(&cwd, &r), "matches");
    fs::write(cwd.join("main.rs"), "fn start() { run() }").unwrap();
    assert_eq!(check(&cwd, &r), "changed");
    fs::write(cwd.join("main.rs"), "fn other() {}").unwrap();
    assert_eq!(check(&cwd, &r), "symbol_missing");
    let mut current = reference("src/main.rs");
    current.symbol = Some("other".into());
    enrich(&cwd, std::slice::from_mut(&mut current));
    let mut body = json!({"results":[
        {"id":"a","score":0.08,"references":[r]},
        {"id":"neutral","score":0.0201},
        {"id":"b","score":0.02,"references":[{"path":"src/main.rs"}]},
        {"id":"c","score":0.018,"references":[r]},
        {"id":"d","score":0.0179,"references":[current]},
        {"id":"e","score":0.01}
    ]});
    annotate(&cwd, &mut body, Instant::now() + AUTOMATIC);
    let hits = body["results"].as_array().unwrap();
    assert_eq!(
        hits.iter()
            .map(|h| h["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["a", "neutral", "b", "d", "c", "e"]
    );
    assert_eq!(hits[2]["checkout"], "unknown");
    assert_eq!(hits[3]["checkout"], "matches");
    assert_eq!(hits[4]["score"], 0.018);
    assert!(!body.to_string().contains("main.rs"));
    fs::remove_file(cwd.join("main.rs")).unwrap();
    assert_eq!(check(&cwd, &r), "missing");
}

#[cfg(unix)]
#[test]
fn historical_refs_detached_divergence_and_exact_move() {
    let tmp = fixture();
    let root = tmp.path();
    let mut r = reference("src/main.rs");
    enrich(root, std::slice::from_mut(&mut r));
    let head = r.commit.clone().unwrap();
    git(root, &["checkout", "-qb", "side"]);
    assert_eq!(check(root, &r), "other_branch");
    git(root, &["commit", "--allow-empty", "-qm", "side"]);
    let mut historical = reference("src/main.rs");
    historical.commit = Some(head.clone());
    assert_eq!(check(root, &historical), "unknown");
    historical.branch = r.branch.clone();
    assert_eq!(check(root, &historical), "other_branch");
    let mut old = reference("src/main.rs");
    old.commit = Some(git(root, &["rev-parse", "HEAD"]));
    git(root, &["checkout", "-q", "--detach", &head]);
    let mut detached = reference("src/main.rs");
    enrich(root, std::slice::from_mut(&mut detached));
    assert_eq!(detached.commit, Some(head));
    assert_eq!(detached.branch, None);
    assert_eq!(check(root, &old), "divergent");
    let mut conflicting = reference("src/main.rs");
    conflicting.hash = Some("explicit".into());
    let expected = [old, conflicting, r.clone()];
    let mut refs = expected.clone();
    enrich(root, &mut refs);
    assert_eq!(refs, expected);
    git(root, &["checkout", "-q", "main"]);
    git(root, &["mv", "src/main.rs", "src/moved.rs"]);
    git(root, &["commit", "-qm", "rename"]);
    assert_eq!(check(root, &r), "moved");
    let cli = serde_json::from_value(serde_json::to_value(r).unwrap()).unwrap();
    assert_eq!(
        verify(root, "fixture", &[cli])["references"][0]["checkout"],
        "moved"
    );
}

#[cfg(unix)]
#[test]
fn skips_unsafe_paths_large_files_and_repo_commands() {
    use std::os::unix::fs::symlink;
    let tmp = fixture();
    let root = tmp.path();
    fs::write(root.join("untracked"), "untracked").unwrap();
    fs::write(root.join("large"), vec![0; 1024 * 1024 + 1]).unwrap();
    symlink("src/main.rs", root.join("link")).unwrap();
    git(root, &["add", "--", "link", "large"]);
    git(root, &["config", "core.fsmonitor", "touch executed"]);
    git(root, &["config", "filter.bad.clean", "touch executed"]);
    fs::write(root.join(".gitattributes"), "* filter=bad").unwrap();
    let mut refs = ["link", "large", "untracked", "../file"].map(reference);
    let expected = refs.clone();
    enrich(root, &mut refs);
    assert_eq!(refs, expected);
    for r in &refs {
        assert_eq!(check(root, r), "unknown");
    }
    fs::rename(root.join("src"), root.join("actual")).unwrap();
    symlink("actual", root.join("src")).unwrap();
    assert_eq!(check(root, &reference("src/main.rs")), "unknown");
    assert!(!root.join("executed").exists());
}

#[cfg(unix)]
#[test]
fn generated_branch_must_pass_capture_screening() {
    let tmp = fixture();
    let root = tmp.path();
    git(root, &["checkout", "-qb", "feature/token=fixture_value"]);
    let mut r = reference("src/main.rs");
    enrich(root, std::slice::from_mut(&mut r));
    assert!(r.hash.is_some() && r.commit.is_some() && r.branch.is_none());
    validate_capture_metadata(&[], &[r], Importance::Normal).unwrap();
}

#[cfg(unix)]
#[test]
fn checks_the_actual_worktree_and_rejects_redirected_roots() {
    let tmp = fixture();
    let root = tmp.path();
    let workspace = tempfile::tempdir().unwrap();
    let linked = workspace.path().join("linked");
    git(
        root,
        &["worktree", "add", "-qb", "topic", linked.to_str().unwrap()],
    );
    fs::write(linked.join("src/main.rs"), "fn worktree_only() {}").unwrap();
    let mut r = reference("src/main.rs");
    r.symbol = Some("worktree_only".into());
    enrich(&linked, std::slice::from_mut(&mut r));
    assert_eq!(r.branch.as_deref(), Some("topic"));
    assert_eq!(check(&linked, &r), "matches");
    assert_eq!(check(root, &r), "symbol_missing");
    git(root, &["config", "core.worktree", linked.to_str().unwrap()]);
    let mut untrusted = reference("src/main.rs");
    enrich(root, std::slice::from_mut(&mut untrusted));
    assert_eq!(untrusted, reference("src/main.rs"));
    assert_eq!(check(root, &r), "unknown");
}

#[cfg(unix)]
#[test]
fn full_capture_batch_excludes_sensitive_tracked_files() {
    let tmp = fixture();
    let root = tmp.path();
    let mut batch: Vec<_> = (0..16)
        .map(|i| reference(&format!("source-{i}.rs")))
        .collect();
    let mut private = [
        ".ENV.Local",
        "src/.envrc",
        ".nPmRc",
        "Id_Ed25519",
        "backup.PeM",
        "key.p12",
        "src/CREDENTIALS.json",
        "config.TOML",
        ".gitConfig",
        ".AnKi.ToMl",
        "Agent.Token",
        ".NeTrC",
        ".yarnrc.yml",
        "terraform.tfstate",
        "src/production.TFSTATE.BACKUP",
        "terraform.tfstate.123456.backup",
    ]
    .map(reference);
    for r in batch.iter().chain(&private) {
        fs::write(root.join(&r.path), "fixture").unwrap();
    }
    git(root, &["add", "--force", "--", "."]);
    enrich(root, &mut batch);
    assert!(
        batch
            .iter()
            .all(|r| r.hash.is_some() && r.commit.is_some() && r.branch.as_deref() == Some("main"))
    );
    let original = private.clone();
    enrich(root, &mut private);
    assert_eq!(private, original);
    let mut body =
        json!({"results": private.iter().map(|r|json!({"references":[r]})).collect::<Vec<_>>()});
    annotate(root, &mut body, Instant::now() + AUTOMATIC);
    assert!(
        body["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h == &json!({"checkout":"unknown"}))
    );
}

#[test]
fn cli_root_rejects_ancestor_worktree_and_preserves_non_git_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().canonicalize().unwrap();
    let checkout = parent.join("repo");
    let child = checkout.join("src");
    fs::create_dir_all(&child).unwrap();
    assert_eq!(repository::root_in(&child).unwrap(), child);
    fs::write(parent.join(".anki.toml"), "[project]\nid='fixture'").unwrap();
    assert_eq!(repository::root_in(&child).unwrap(), parent);

    git(&checkout, &["init", "-q", "-b", "main"]);
    assert_eq!(repository::root_in(&child).unwrap(), checkout);
    git(
        &checkout,
        &["config", "core.worktree", parent.to_str().unwrap()],
    );
    assert!(repository::root_in(&checkout).is_err());
    assert!(repository::root_in(&child).is_err());
}

#[cfg(unix)]
#[test]
fn ignores_checkout_git_on_path() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    // Isolate PATH changes from all other tests in this process.
    if env::var_os("ANKI_GIT_PATH_FIXTURE").is_some() {
        let cwd = env::current_dir().unwrap();
        let mut r = reference("src/main.rs");
        enrich(&cwd, std::slice::from_mut(&mut r));
        assert_eq!(check(&cwd, &r), "matches");
        assert_eq!(
            branch(Some("current".into())).unwrap().as_deref(),
            Some("main")
        );
        return;
    }
    let tmp = fixture();
    let root = tmp.path();
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    let fake = bin.join("git");
    fs::write(&fake, "#!/bin/sh\necho invoked > executed\nexit 1\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(&fake, outside.path().join("git")).unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .env_clear()
        .current_dir(root)
        .env("HOME", root)
        .env("ANKI_GIT_PATH_FIXTURE", "1")
        .env(
            "PATH",
            env::join_paths([outside.path(), &bin, Path::new(".")]).unwrap(),
        )
        .args(["--exact", "git::tests::ignores_checkout_git_on_path"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!root.join("executed").exists());
}

#[cfg(unix)]
#[test]
fn rejects_unregistered_gitfile_and_redirected_metadata() {
    use std::os::unix::fs::symlink;
    let tmp = fixture();
    let root = tmp.path().canonicalize().unwrap();
    let reject = |cwd: &Path| {
        assert!(Repository::discover(cwd, Instant::now() + AUTOMATIC).is_none());
        let mut r = reference("src/main.rs");
        enrich(cwd, std::slice::from_mut(&mut r));
        assert_eq!(r, reference("src/main.rs"));
    };
    let inner = root.join("src");
    let marker = inner.join(".git");
    fs::write(&marker, "gitdir: ../.git\n").unwrap();
    reject(&inner);
    fs::remove_file(&marker).unwrap();
    symlink("does-not-exist", &marker).unwrap();
    reject(&inner);
    let common = root.join(".git/commondir");
    fs::write(&common, ".\n").unwrap();
    reject(&root);
    fs::remove_file(&common).unwrap();
    symlink("missing", &common).unwrap();
    reject(&root);
}

#[test]
fn canonical_fallback_only_opens_manual_files_inside_project() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    fs::create_dir(&root).unwrap();
    let path = Path::new("untracked.txt");
    fs::write(root.join(path), "fixture").unwrap();
    fs::write(tmp.path().join("outside"), "fixture").unwrap();
    assert!(files::open_canonical(&root, path, true).is_ok());
    assert!(files::open_canonical(&root, path, false).is_err());
    assert!(files::open_canonical(&root, Path::new("../outside"), true).is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../outside", root.join("alias")).unwrap();
        assert!(files::open_canonical(&root, Path::new("alias"), true).is_err());
    }
}

#[test]
fn manual_verification_streams_large_files_and_marks_incomplete() {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut file = fs::File::create(root.join("large")).unwrap();
    let mut chunk = vec![b'a'; 64 * 1024];
    chunk[64 * 1024 - 2..].copy_from_slice(b"fn");
    file.write_all(&chunk).unwrap();
    let mut hash = Sha256::new_with_prefix(&chunk);
    chunk.fill(b'b');
    chunk[..5].copy_from_slice(b" test");
    for _ in 0..256 {
        file.write_all(&chunk).unwrap();
        hash.update(&chunk);
    }
    drop(file);
    fs::File::create(root.join("limit"))
        .unwrap()
        .set_len(257 * 1024 * 1024)
        .unwrap();
    let mut refs = ["large", "limit"].map(|path| crate::Reference {
        path: path.into(),
        symbol: Some("fn test".into()),
        ..Default::default()
    });
    refs[0].hash = Some(format!("{:x}", hash.finalize()));
    let report = verify(root, "fixture", &refs);
    assert_eq!(report["stale"], 0);
    assert_eq!(report["incomplete"], 1);
    assert_eq!(report["references"][0]["checkout"], "matches");
    assert_eq!(report["references"][1]["checkout"], "unknown");
    assert_eq!(report["references"][1]["stale"], false);
    assert_eq!(
        report["references"][1]["issues"],
        json!(["file unavailable or verification limit reached"])
    );
}

#[cfg(unix)]
#[test]
fn six_historical_files_share_one_recent_ancestor_walk() {
    let tmp = fixture();
    let root = tmp.path();
    let mut refs: Vec<_> = (0..6)
        .map(|i| reference(&format!("src/file-{i}.rs")))
        .collect();
    for r in &refs {
        fs::write(root.join(&r.path), "fixture").unwrap();
    }
    git(root, &["add", "--", "src"]);
    git(root, &["commit", "-qm", "files"]);
    enrich(root, &mut refs);
    for r in &mut refs {
        r.commit = Some(git(root, &["rev-parse", "HEAD"]));
        git(root, &["commit", "--allow-empty", "-qm", "next"]);
    }
    refs[0].commit.as_mut().unwrap().make_ascii_uppercase();
    let mut checkout = Checkout::load(
        root,
        refs.iter(),
        Instant::now() + AUTOMATIC,
        Purpose::Recall,
    );
    for r in &refs {
        assert_eq!(checkout.check(r).state.name(), "matches");
    }
    // Discovery, one index lookup and one bounded walk for the entire response.
    assert_eq!(checkout.repo.unwrap().git.commands_used(), 3);
    let mut response =
        json!({"results":refs.iter().map(|r|json!({"references":[r]})).collect::<Vec<_>>()});
    annotate(root, &mut response, Instant::now() + AUTOMATIC);
    assert_eq!(
        response["results"],
        json!(vec![json!({"checkout":"matches"}); 6])
    );
}

#[cfg(unix)]
#[test]
fn recent_walk_misses_use_exact_ancestry_and_shallow_stays_conservative() {
    use std::{io::Write, process::Stdio};
    let tmp = fixture();
    let root = tmp.path();
    let base = git(root, &["rev-parse", "HEAD"]);
    // Build a history beyond the walk limit with one local fixture process.
    let mut import = Command::new("git")
        .env_clear()
        .env("PATH", env::var_os("PATH").unwrap())
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = import.stdin.take().unwrap();
    for i in 0..66 {
        writeln!(input,"commit refs/heads/main\ncommitter Fixture <fixture@example.invalid> {} +0000\ndata 1\nx",1_700_000_000+i).unwrap();
        if i == 0 {
            writeln!(input, "from {base}").unwrap();
        }
        writeln!(input).unwrap();
    }
    drop(input);
    assert!(import.wait().unwrap().success());
    let parent = git(root, &["rev-parse", "HEAD^"]);
    let missing = "f".repeat(40);
    let mut repo = Repository::discover(root, Instant::now() + AUTOMATIC).unwrap();
    repo.cache_recent_ancestors(
        [
            parent.as_str(),
            &parent.to_ascii_uppercase(),
            &repo.head.clone(),
            &base[..12],
        ]
        .into_iter(),
    );
    assert_eq!(repo.git.commands_used(), 1);
    repo.cache_recent_ancestors([base.as_str(), &parent, &missing].into_iter());
    assert_eq!(repo.ancestor(&parent), Some(true));
    assert_eq!(repo.git.commands_used(), 2);
    assert_eq!(repo.ancestor(&base), Some(true));
    assert_eq!(repo.ancestor(&base[..12]), Some(true));
    assert_eq!(repo.ancestor(&missing), None);
    assert_eq!(repo.git.commands_used(), 5);

    fs::write(root.join(".git/shallow"), format!("{}\n", repo.head)).unwrap();
    let mut shallow = Repository::discover(root, Instant::now() + AUTOMATIC).unwrap();
    shallow.cache_recent_ancestors([base.as_str(), &parent].into_iter());
    assert_eq!(shallow.git.commands_used(), 1);
    assert_eq!(shallow.ancestor(&base), None);
}
