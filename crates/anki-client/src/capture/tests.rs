use super::*;
use std::thread;
use tempfile::tempdir;

const EMPTY: &[u8] = b"[]";

fn git_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("HEAD"), "ref: refs/heads/main\n")?;
    Ok(())
}

#[test]
fn config_defaults_on_and_respects_opt_out_and_invalid_values() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let config = home.join("config.toml");
    assert!(Config::default().capture.enabled);
    assert!(enabled(home)?);
    assert_eq!(mode(home)?, AutomationMode::Capture);
    fs::write(&config, "[capture]\n")?;
    assert!(enabled(home)?);
    let id = begin(home, "codex", "s", Some("1"), home)?;
    fs::write(&config, "[capture]\nenabled = false")?;
    assert!(!enabled(home)?);
    assert!(begin(home, "codex", "s", Some("2"), home).is_err());
    assert!(validate_review(home, id, home, EMPTY).is_err());
    assert!(request_review(home, "codex", "s", Some("1")).is_err());
    fs::remove_file(&config)?;
    assert_eq!(request_review(home, "codex", "s", Some("1"))?, None);
    begin(home, "codex", "s", Some("2"), home)?;
    fs::write(&config, "[capture]\nenabled = true")?;
    fs::File::options()
        .write(true)
        .open(&config)?
        .set_modified(SystemTime::now())?;
    assert!(enabled(home)?);
    assert_eq!(request_review(home, "codex", "s", Some("2"))?, None);
    for invalid in [
        "[capture",
        "[capture]\nenabled = 'false'",
        "[capture]\nenable = false",
        "[automation]\nmode = 'auto'",
        "[automation]\nmode = true",
        "[automation]\nmod = 'off'",
    ] {
        fs::write(&config, invalid)?;
        assert!(enabled(home).is_err());
    }
    Ok(())
}

#[test]
fn full_is_a_capture_alias_and_legacy_opt_out_wins() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    for mode_name in ["full", "capture", "off"] {
        let config = format!("[automation]\nmode='{mode_name}'");
        fs::write(home.join("config.toml"), &config)?;
        assert_eq!(enabled(home)?, mode_name != "off");
        if mode_name != "off" {
            assert_eq!(mode(home)?, AutomationMode::Capture);
            let id = begin(home, "codex", mode_name, None, home)?;
            validate_review(home, id, home, EMPTY)?;
            complete(home, id, EMPTY)?;
            assert_eq!(request_review(home, "codex", mode_name, None)?, None);
        }
        fs::write(
            home.join("config.toml"),
            format!("{config}\n[capture]\nenabled=false"),
        )?;
        assert_eq!(mode(home)?, AutomationMode::Off);
    }
    Ok(())
}

#[test]
fn legacy_pending_assignments_do_not_prompt_capture_again() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let id = begin(home, "codex", "session", Some("turn"), home)?;
    validate_review(home, id, home, EMPTY)?;
    let path = home.join(STATE);
    let mut state: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    state[0]["maintenance"] = serde_json::json!(true);
    fs::write(&path, serde_json::to_vec(&state)?)?;
    assert_eq!(
        request_reminder(home, "codex", "session", Some("turn"), home)?,
        None
    );
    assert!(validate_review(home, id, home, EMPTY).is_err());
    assert!(!fs::read_to_string(path)?.contains("maintenance"));
    Ok(())
}

#[test]
fn only_the_latest_prepared_prompt_can_activate() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let other = tempdir()?;
    for (provider, first, second) in [("codex", Some("one"), Some("two")), ("claude", None, None)] {
        let prepare = |turn| prepare_prompt(home, provider, "session", turn, Some(home));
        let stop = |turn| request_reminder(home, provider, "session", turn, home);
        let early = prepare(first)?.unwrap();
        assert_eq!(stop(first)?, None);
        assert!(validate_review(home, early, home, EMPTY).is_err());
        let latest = prepare(second)?.unwrap();
        assert_ne!(early, latest);
        assert!(activate_prompt(home, latest, other.path()).is_err());
        assert_eq!(stop(second)?, None);
        activate_prompt(home, latest, home)?;
        assert!(activate_prompt(home, early, home).is_err());
        assert!(activate_prompt(home, latest, home).is_err());
        assert!(validate_review(home, early, home, EMPTY).is_err());
        assert_eq!(stop(second)?, Some(Reminder(latest)));
        assert_eq!(stop(first)?, None);
    }
    Ok(())
}

#[test]
fn nearest_git_root_only_and_no_project_writes() -> Result<()> {
    let tmp = tempdir()?;
    let root = tmp.path().join("Repo.Name_2");
    let nested = root.join("Étude Tools");
    let work = nested.join("src");
    fs::create_dir_all(&work)?;
    assert_eq!(project_name(&work)?, None);
    git_dir(&root.join(".git"))?;
    assert_eq!(project_name(&work)?.as_deref(), Some("Repo.Name_2"));
    fs::create_dir(nested.join(".git"))?;
    assert_eq!(project_name(&work)?, None);
    fs::remove_dir(nested.join(".git"))?;
    fs::write(nested.join(".git"), "gitdir: ../.git/worktrees/example\n")?;
    assert_eq!(project_name(&work)?, None);
    git_dir(&root.join(".git/worktrees/example"))?;
    assert_eq!(project_name(&work)?.as_deref(), Some("Étude Tools"));
    for marker in [
        "",
        "gitdir: ",
        "not a gitdir",
        "gitdir: foo\nother",
        "gitdir: https://example.invalid",
    ] {
        fs::write(nested.join(".git"), marker)?;
        assert_eq!(project_name(&work)?, None);
    }
    for name in [
        ".hidden",
        "unsafe.",
        "bad:name",
        " leading",
        "trailing ",
        "ghp_0123456789abcdef",
    ] {
        let dir = root.join(name);
        git_dir(&dir.join(".git"))?;
        assert_eq!(project_name(&dir)?, None);
    }
    for dir in [&root, &nested, &work] {
        assert!(!dir.join(".anki.toml").exists());
    }
    Ok(())
}

#[test]
fn only_current_turn_can_remind_or_complete_and_retries_preserve_status() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let start = |turn| begin(home, "codex", "s", Some(turn), home);
    let stop = |turn| request_review(home, "codex", "s", turn);
    let first = start("first")?;
    assert_eq!(first, start("first")?);
    assert_eq!(stop(None)?, None);
    assert_eq!(stop(Some("other"))?, None);
    assert_eq!(request_review(home, "claude", "s", Some("first"))?, None);
    assert_eq!(request_review(home, "codex", "other", Some("first"))?, None);
    validate_review(home, first, home, EMPTY)?;
    complete(home, first, EMPTY)?;
    assert_eq!(first, start("first")?);
    validate_review(home, first, home, EMPTY)?;
    assert_eq!(stop(Some("first"))?, None);

    let old = start("old")?;
    let latest = start("latest")?;
    assert!(start("old").is_err());
    assert!(validate_review(home, old, home, EMPTY).is_err());
    assert!(validate_review(home, Uuid::new_v4(), home, EMPTY).is_err());
    assert!(complete(home, old, EMPTY).is_err());
    assert_eq!(stop(Some("old"))?, None);
    assert_eq!(stop(Some("latest"))?, Some(latest));
    assert_eq!(latest, start("latest")?);
    assert_eq!(stop(Some("latest"))?, None);
    validate_review(home, latest, home, EMPTY)?;
    complete(home, latest, EMPTY)?;
    Ok(())
}

#[test]
fn no_turn_id_rotates_by_prompt_and_isolates_providers() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let a = begin(home, "claude", "s", None, home)?;
    let b = begin(home, "codex", "s", None, home)?;
    validate_review(home, a, home, EMPTY)?;
    complete(home, a, EMPTY)?;
    let c = begin(home, "claude", "s", None, home)?;
    assert_ne!(a, c);
    assert!(!c.is_nil());
    assert!(complete(home, a, EMPTY).is_err());
    assert_eq!(request_review(home, "claude", "s", Some("t"))?, None);
    assert_eq!(request_review(home, "claude", "s", None)?, Some(c));
    assert_eq!(request_review(home, "claude", "s", None)?, None);
    assert_eq!(request_review(home, "codex", "s", None)?, Some(b));
    Ok(())
}

#[test]
fn nonce_is_bound_to_link_git_root_or_exact_directory_without_raw_data() -> Result<()> {
    let tmp = tempdir()?;
    let home = tmp.path().join("home");
    let root = tmp.path().join("one/private-project");
    let child = root.join("child");
    let other = tmp.path().join("two/private-project");
    fs::create_dir_all(&child)?;
    fs::create_dir_all(&other)?;
    let start = |turn| begin(&home, "local-provider", "local-session", Some(turn), &root);
    let id = start("local-turn1")?;
    validate_review(&home, id, &root, EMPTY)?;
    assert!(validate_review(&home, id, &child, EMPTY).is_err());
    git_dir(&root.join(".git"))?;
    git_dir(&other.join(".git"))?;
    let id = start("local-turn2")?;
    validate_review(&home, id, &child, EMPTY)?;
    assert!(validate_review(&home, id, &other, EMPTY).is_err());
    let link = "[project]\nid='private_id'";
    fs::write(root.join(".anki.toml"), link)?;
    fs::write(other.join(".anki.toml"), link)?;
    assert!(validate_review(&home, id, &child, EMPTY).is_err());
    let id = start("local-turn3")?;
    validate_review(&home, id, &child, EMPTY)?;
    validate_review(&home, id, &other, EMPTY)?;
    fs::write(child.join(".anki.toml"), "[project]\nid='nested'")?;
    assert!(validate_review(&home, id, &child, EMPTY).is_err());
    let raw = fs::read_to_string(home.join(STATE))?;
    for value in [
        "private-project",
        "private_id",
        "local-provider",
        "local-session",
        "local-turn",
        tmp.path().to_str().unwrap(),
    ] {
        assert!(!raw.contains(value));
    }
    Ok(())
}

#[test]
fn concurrent_sessions_survive_and_only_one_stop_wins() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let ids = thread::scope(|s| {
        let writers: Vec<_> = (0..8)
            .map(|i| s.spawn(move || begin(home, "codex", &i.to_string(), Some("turn"), home)))
            .collect();
        writers
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Result<Vec<_>>>()
    })?;
    for &id in &ids {
        validate_review(home, id, home, EMPTY)?;
    }
    let winners = thread::scope(|s| {
        let readers: Vec<_> = (0..8)
            .map(|_| s.spawn(|| request_review(home, "codex", "0", Some("turn"))))
            .collect();
        readers
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Result<Vec<_>>>()
    })?;
    assert_eq!(
        winners.into_iter().flatten().collect::<Vec<_>>(),
        vec![ids[0]]
    );
    Ok(())
}

#[test]
fn bounded_history_expires_without_extending_on_retry() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let start = |i: usize| begin(home, "codex", &i.to_string(), Some("turn"), home);
    let first = start(0)?;
    for i in 1..=MAX_REVIEWS {
        start(i)?;
    }
    let raw = fs::read(home.join(STATE))?;
    assert!(raw.len() <= 32 * 1024);
    let mut reviews: Vec<Review> = serde_json::from_slice(&raw)?;
    assert_eq!(reviews.len(), MAX_REVIEWS);
    assert!(validate_review(home, first, home, EMPTY).is_err());
    let old = reviews[0].id;
    reviews[0].created -= Duration::from_secs(TTL_SECS);
    reviews[1].created += Duration::from_secs(60);
    fs::write(home.join(STATE), serde_json::to_vec(&reviews)?)?;
    assert!(validate_review(home, old, home, EMPTY).is_err());
    assert_eq!(request_review(home, "codex", "1", Some("turn"))?, None);
    assert_eq!(request_review(home, "codex", "2", Some("turn"))?, None);
    assert_eq!(
        request_review(home, "codex", "3", Some("turn"))?,
        Some(reviews[2].id)
    );
    Ok(())
}

#[test]
fn lock_contention_and_corrupt_state_fail_without_overwrite() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let guard = lock(home)?;
    let start = Instant::now();
    assert!(begin(home, "codex", "s", None, home).is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
    drop(guard);
    begin(home, "codex", "s", None, home)?;
    for invalid in ["invalid".to_owned(), " ".repeat(32 * 1024 + 1)] {
        fs::write(home.join(STATE), &invalid)?;
        assert!(request_review(home, "codex", "s", None).is_err());
        assert_eq!(fs::read_to_string(home.join(STATE))?, invalid);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn no_links_or_loose_permissions() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    let temp = tempdir()?;
    let home = temp.path().join("home");
    let start = || begin(&home, "codex", "s", None, &home);
    fs::create_dir(&home)?;
    start()?;
    let target = temp.path().join("other");
    fs::write(&target, "[]")?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    for file in [STATE, LOCK] {
        let path = home.join(file);
        assert_eq!(path.metadata()?.mode() & 0o777, 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(start().is_err());
        fs::remove_file(&path)?;
        symlink(&target, &path)?;
        assert!(start().is_err());
        fs::remove_file(&path)?;
        fs::hard_link(&target, &path)?;
        assert!(start().is_err());
        fs::remove_file(&path)?;
        assert_eq!(fs::read_to_string(&target)?, "[]");
        start()?;
    }
    symlink(&home, temp.path().join("alias"))?;
    assert!(begin(&temp.path().join("alias"), "codex", "s", None, &home).is_err());
    symlink(&target, home.join("config.toml"))?;
    assert!(enabled(&home).is_err());
    git_dir(&temp.path().join(".git"))?;
    symlink(temp.path().join(".git"), home.join(".git"))?;
    assert_eq!(project_name(&home)?, None);
    fs::remove_file(home.join(".git"))?;
    fs::create_dir(home.join(".git"))?;
    symlink(temp.path().join(".git/HEAD"), home.join(".git/HEAD"))?;
    assert_eq!(project_name(&home)?, None);
    fs::remove_file(home.join(".git/HEAD"))?;
    fs::remove_dir(home.join(".git"))?;
    symlink(temp.path().join(".git"), home.join("linked"))?;
    fs::write(home.join(".git"), "gitdir: linked\n")?;
    assert_eq!(project_name(&home)?, None);
    Ok(())
}

#[test]
fn empty_and_nonempty_batches_reserve_exact_bytes_until_success() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let data: &[u8] = br#"[{"title":"sample-title"}]"#;
    for (batch, changed) in [(EMPTY, data), (data, EMPTY)] {
        let id = begin(home, "claude", "s", None, home)?;
        assert!(complete(home, id, batch).is_err());
        validate_review(home, id, home, batch)?;
        validate_review(home, id, home, batch)?;
        assert!(validate_review(home, id, home, changed).is_err());
        assert!(complete(home, id, changed).is_err());
        assert_eq!(request_review(home, "claude", "s", None)?, Some(id));
        complete(home, id, batch)?;
        validate_review(home, id, home, batch)?;
        complete(home, id, batch)?;
        assert!(validate_review(home, id, home, changed).is_err());
        assert!(!fs::read_to_string(home.join(STATE))?.contains("sample-title"));
    }
    Ok(())
}

#[test]
fn concurrent_different_preflights_only_reserve_one_batch() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let id = begin(home, "codex", "s", Some("1"), home)?;
    let (a, b) = thread::scope(|s| {
        let a = s.spawn(|| validate_review(home, id, home, EMPTY));
        let b = s.spawn(|| validate_review(home, id, home, b"[{}]"));
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_ne!(a.is_ok(), b.is_ok());
    let batch = if a.is_ok() { EMPTY } else { b"[{}]" };
    complete(home, id, batch)?;
    assert_eq!(request_review(home, "codex", "s", Some("1"))?, None);
    Ok(())
}
