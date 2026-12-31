use super::*;
use std::thread;
use tempfile::tempdir;

const EMPTY: &[u8] = b"[]";

fn git_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    fs::write(dir.join("HEAD"), "ref: refs/heads/main\n")?;
    Ok(())
}

fn repository(root: &Path) -> Result<PathBuf> {
    let common = root.join(".git");
    git_dir(&common)?;
    fs::create_dir_all(common.join("objects"))?;
    fs::create_dir_all(common.join("refs/heads"))?;
    Ok(common)
}

// Build Git's on-disk registration in a disposable repository without
// invoking Git, inheriting its configuration or executing hooks.
fn linked_checkout(main: &Path, root: &Path) -> Result<PathBuf> {
    let common = repository(main)?;
    let name = root.file_name().unwrap().to_str().unwrap();
    let admin = common.join("worktrees").join(name);
    fs::create_dir_all(&admin)?;
    fs::write(admin.join("HEAD"), format!("ref: refs/heads/{name}\n"))?;
    fs::create_dir_all(root)?;
    let marker = root.join(".git");
    fs::write(&marker, format!("gitdir: {}\n", admin.display()))?;
    fs::write(admin.join("commondir"), "../..\n")?;
    fs::write(admin.join("gitdir"), format!("{}\n", marker.display()))?;
    Ok(admin)
}

#[test]
fn inspection_stops_at_untrusted_inner_markers() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path().canonicalize()?;
    let main = base.join("main");
    let inner = main.join("inner");
    let marker = inner.join(".git");
    assert_eq!(inspection_root(&base), None);
    let common = repository(&main)?;
    fs::create_dir(&inner)?;
    assert_eq!(inspection_root(&inner).as_ref(), Some(&main));
    git_dir(&marker)?;
    assert_eq!(project_name(&inner)?.as_deref(), Some("inner"));
    assert_eq!(inspection_root(&inner), None);
    fs::remove_file(marker.join("HEAD"))?;
    fs::remove_dir(&marker)?;
    fs::write(&marker, "gitdir: ../.git")?;
    assert_eq!(inspection_root(&inner), None);
    fs::write(&marker, "gitdir: missing")?;
    assert_eq!(inspection_root(&inner), None);
    fs::remove_file(&marker)?;
    let admin = linked_checkout(&main, &inner)?;
    assert_eq!(inspection_root(&inner).as_ref(), Some(&inner));
    fs::write(common.join("commondir"), ".")?;
    assert_eq!(inspection_root(&main), None);
    assert_eq!(inspection_root(&inner), None);
    fs::remove_file(common.join("commondir"))?;
    #[cfg(unix)]
    for path in [
        common.join("config"),
        admin.join("config.worktree"),
        admin.join("index"),
    ] {
        std::os::unix::fs::symlink(common.join("HEAD"), &path)?;
        assert_eq!(inspection_root(&inner), None);
        fs::remove_file(path)?;
    }
    fs::remove_file(admin.join("gitdir"))?;
    assert_eq!(inspection_root(&inner), None);
    Ok(())
}

#[test]
fn real_clones_with_the_same_link_cannot_exchange_reviews() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path().canonicalize()?;
    let home = base.join("home");
    let first = base.join("one/repo");
    let other = base.join("two/repo");
    for root in [&first, &other] {
        repository(root)?;
        fs::write(root.join(".anki.toml"), "[project]\nid='shared'")?;
    }
    let child = first.join("src");
    fs::create_dir(&child)?;
    let id = begin(&home, "codex", "session", None, &child)?;
    assert!(validate_review(&home, id, &other, EMPTY).is_err());
    assert_eq!(
        request_reminder(&home, "codex", "session", None, &other, false)?,
        None
    );
    validate_review(&home, id, &first, EMPTY)?;
    Ok(())
}

#[test]
fn linked_checkouts_share_project_but_isolate_receipts() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path().canonicalize()?;
    let home = base.join("home");
    let main = base.join("repos/Main Repo");
    let first = base.join("first");
    let second = base.join("second");
    let child = first.join("src");
    linked_checkout(&main, &first)?;
    linked_checkout(&main, &second)?;
    fs::create_dir(&child)?;
    fs::write(base.join("repos/.anki.toml"), "[project]\nid='unrelated'")?;
    assert_eq!(project_in(&child)?, None);
    assert_eq!(project_name(&child)?.as_deref(), Some("Main Repo"));
    assert_eq!(project_name(&second)?.as_deref(), Some("Main Repo"));
    let link = "[project]\nid='shared_id'";
    fs::write(main.join(".anki.toml"), link)?;
    assert_eq!(worktree_project(&child)?.as_deref(), Some("shared_id"));
    fs::write(first.join(".anki.toml"), link)?;
    fs::write(second.join(".anki.toml"), link)?;
    let id = begin(&home, "codex", "session", None, &child)?;
    for other in [&second, &main] {
        assert!(validate_review(&home, id, other, EMPTY).is_err());
        assert_eq!(
            request_reminder(&home, "codex", "session", None, other, false)?,
            None
        );
    }
    validate_review(&home, id, &first, EMPTY)?;
    fs::write(child.join(".anki.toml"), "[project]\nid='override'")?;
    assert_eq!(project_in(&child)?.as_deref(), Some("override"));
    assert!(validate_review(&home, id, &child, EMPTY).is_err());
    fs::remove_file(first.join(".anki.toml"))?;
    assert_eq!(project_in(&first)?.as_deref(), Some("shared_id"));
    validate_review(&home, id, &first, EMPTY)?;
    let raw = fs::read_to_string(home.join(STATE))?;
    for private in ["first", "Main Repo", "shared_id", base.to_str().unwrap()] {
        assert!(!raw.contains(private));
    }
    Ok(())
}

#[test]
fn inheritance_requires_reciprocal_local_registration_and_safe_link() -> Result<()> {
    let tmp = tempdir()?;
    let base = tmp.path().canonicalize()?;
    let main = base.join(".private");
    let root = base.join("topic");
    let admin = linked_checkout(&main, &root)?;
    let marker = root.join(".git");
    let link = main.join(".anki.toml");
    fs::write(&marker, "gitdir: ../.private/.git/worktrees/topic\n")?;
    fs::write(admin.join("gitdir"), "../../../../topic/.git\n")?;
    assert_eq!(project_name(&root)?, None);
    for invalid in ["[project]\nid='../bad'".to_owned(), "x".repeat(16385)] {
        fs::write(&link, invalid)?;
        let err = worktree_project(&root).unwrap_err();
        assert!(!format!("{err:#}").contains(".private"));
    }
    fs::write(&link, "[project]\nid='valid'")?;
    assert_eq!(worktree_project(&root)?.as_deref(), Some("valid"));
    for (name, wrong) in [("commondir", ".."), ("gitdir", "../../HEAD")] {
        let file = admin.join(name);
        let original = fs::read(&file)?;
        fs::remove_file(&file)?;
        assert_eq!(worktree_project(&root)?, None);
        fs::write(&file, wrong)?;
        assert_eq!(worktree_project(&root)?, None);
        fs::write(&file, "a".repeat(4097))?;
        assert_eq!(
            worktree_project(&root).unwrap_err().to_string(),
            "invalid Git marker"
        );
        fs::write(file, original)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        fs::rename(&link, main.join("saved"))?;
        symlink("saved", &link)?;
        assert!(worktree_project(&root).is_err());
        symlink(&main, base.join("alias"))?;
        fs::write(&marker, "gitdir: ../alias/.git/worktrees/topic")?;
        assert_eq!(worktree_project(&root)?, None);
    }
    fs::rename(main.join(".git/worktrees"), main.join(".git/modules"))?;
    fs::write(&marker, "gitdir: ../.private/.git/modules/topic")?;
    assert_eq!(worktree_project(&root)?, None);
    assert_eq!(project_name(&root)?.as_deref(), Some("topic"));
    assert_eq!(inspection_root(&root), None);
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
        request_reminder(home, "codex", "session", Some("turn"), home, false)?,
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
        let stop = |turn| request_reminder(home, provider, "session", turn, home, false);
        let early = prepare(first)?.unwrap();
        assert_eq!(stop(first)?, None);
        assert!(validate_review(home, early, home, EMPTY).is_err());
        let latest = prepare(second)?.unwrap();
        assert_ne!(early, latest);
        assert!(activate_prompt(home, latest, other.path(), false).is_err());
        assert_eq!(stop(second)?, None);
        activate_prompt(home, latest, home, false)?;
        assert!(activate_prompt(home, early, home, false).is_err());
        assert!(activate_prompt(home, latest, home, false).is_err());
        assert!(validate_review(home, early, home, EMPTY).is_err());
        assert_eq!(
            stop(second)?,
            Some(Reminder {
                id: latest,
                reconsidering: false
            })
        );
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
    reviews[0].created -= PENDING_TTL;
    reviews[1].created += Duration::from_secs(60);
    fs::write(home.join(STATE), serde_json::to_vec(&reviews)?)?;
    assert!(
        validate_review(home, old, home, EMPTY)
            .unwrap_err()
            .is::<ReviewExpired>()
    );
    assert_eq!(request_review(home, "codex", "1", Some("turn"))?, None);
    assert_eq!(request_review(home, "codex", "2", Some("turn"))?, None);
    assert_eq!(
        request_review(home, "codex", "3", Some("turn"))?,
        Some(reviews[2].id)
    );
    Ok(())
}

#[test]
fn first_use_opens_one_short_window_and_replays_cannot_extend_it() -> Result<()> {
    for stop_first in [false, true] {
        let dir = tempdir()?;
        let home = dir.path();
        let id = begin(home, "codex", "session", None, home)?;
        let path = home.join(STATE);
        let read = || -> Result<Review> {
            Ok(serde_json::from_slice::<Vec<Review>>(&fs::read(&path)?)?.remove(0))
        };
        let age = |duration| -> Result<SystemTime> {
            let mut receipt = read()?;
            receipt.created -= duration;
            fs::write(&path, serde_json::to_vec(&[&receipt])?)?;
            Ok(receipt.created)
        };
        let stop = || request_review(home, "codex", "session", None);
        let original = age(RECEIPT_TTL)?;
        if stop_first {
            assert_eq!(stop()?, Some(id));
        } else {
            validate_review(home, id, home, EMPTY)?;
        }
        assert!(read()?.created > original);
        let reserved = age(Duration::from_secs(60))?;
        validate_review(home, id, home, EMPTY)?;
        assert_eq!(stop()?, (!stop_first).then_some(id));
        complete(home, id, EMPTY)?;
        validate_review(home, id, home, EMPTY)?;
        assert_eq!(read()?.created, reserved);
        age(RECEIPT_TTL)?;
        assert!(
            validate_review(home, id, home, EMPTY)
                .unwrap_err()
                .is::<ReviewExpired>()
        );
        assert_eq!(stop()?, None);
    }
    Ok(())
}

#[test]
fn a_busy_session_cannot_displace_a_long_turn_with_retired_markers() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let id = begin(home, "codex", "long", None, home)?;
    for i in 0..=MAX_REVIEWS {
        begin(home, "codex", "busy", Some(&i.to_string()), home)?;
    }
    validate_review(home, id, home, EMPTY)?;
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
fn concurrent_stops_get_one_scoped_recheck_with_the_original_deadline() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let other = tempdir()?;
    let turn = Some("turn");
    let id = prepare_prompt(home, "codex", "session", turn, Some(home))?.unwrap();
    activate_prompt(home, id, home, true)?;
    let skip = |id| skip_review(home, id, home, b"no_durable_facts", true);
    let stop = |cwd: &Path| request_reminder(home, "codex", "session", turn, cwd, false);
    skip(id)?;
    assert!(stop(other.path())?.is_none());
    assert!(validate_review(home, id, home, b"save").is_err());
    let path = home.join(STATE);
    let read = || -> Result<Review> {
        Ok(serde_json::from_slice::<Vec<Review>>(&fs::read(&path)?)?.remove(0))
    };
    let mut skipped = read()?;
    skipped.created -= Duration::from_secs(60);
    fs::write(&path, serde_json::to_vec(&[&skipped])?)?;
    skip(id)?;
    let reminders = thread::scope(|s| {
        let workers = (0..4).map(|_| s.spawn(|| stop(home))).collect::<Vec<_>>();
        workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Result<Vec<_>>>()
    })?;
    let mut winners = reminders.into_iter().flatten();
    let reminder = winners.next().unwrap();
    assert!(winners.next().is_none());
    assert!(reminder.reconsidering && reminder.is_current(home, home)?);
    assert_ne!(reminder.id, id);
    assert!(skip(id).is_err());
    assert_eq!(read()?.created, skipped.created);
    assert!(!read()?.recheck);
    let mut expired = read()?;
    expired.created -= RECEIPT_TTL;
    fs::write(&path, serde_json::to_vec(&[expired])?)?;
    assert!(skip(reminder.id).unwrap_err().is::<ReviewExpired>());
    assert!(stop(home)?.is_none());
    Ok(())
}

#[test]
fn an_interrupted_save_cannot_be_replaced_by_a_skip_or_rekeyed() -> Result<()> {
    let dir = tempdir()?;
    let home = dir.path();
    let id = prepare_prompt(home, "claude", "session", None, Some(home))?.unwrap();
    activate_prompt(home, id, home, true)?;
    let skip = || skip_review(home, id, home, b"no_durable_facts", true);
    validate_review(home, id, home, b"save")?;
    assert!(skip().is_err());
    let stop = || request_reminder(home, "claude", "session", None, home, true);
    let reminder = stop()?.unwrap();
    assert!(!reminder.reconsidering);
    assert_eq!(reminder.id, id);
    assert!(skip().is_err());
    complete(home, id, b"save")?;
    assert!(skip().is_err());
    assert!(stop()?.is_none());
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

#[cfg(unix)]
fn commit_fixture(root: &Path, branch: &str) -> Result<()> {
    use std::{env, process::Command};
    for args in [
        &["init", "-q", "-b", branch][..],
        &["add", "--", "."],
        &["commit", "-qm", "fixture"],
    ] {
        let status = Command::new("git")
            .env_clear()
            .env("HOME", root.parent().unwrap())
            .env("PATH", env::var_os("PATH").unwrap())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .status()?;
        ensure!(status.success(), "fixture setup failed");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn enrichment_replays_only_generated_fields_after_edits() -> Result<()> {
    let temp = tempdir()?;
    let home = temp.path().join("home");
    let root = temp.path().join("repo");
    fs::create_dir(&root)?;
    let file = root.join("private_path.rs");
    fs::write(&file, "fn private_symbol() { /* private_file */ }")?;
    commit_fixture(&root, "fixture-branch")?;
    let original: Vec<anki_domain::Reference> = serde_json::from_value(serde_json::json!([{
        "path": "private_path.rs", "symbol": "private_symbol", "branch": "fixture-branch"
    }]))?;
    let batch = serde_json::to_vec(&("private_note", &original, ["private_focus"]))?;
    let id = begin(&home, "codex", "session", None, &root)?;
    let retry = || -> Result<_> {
        let mut refs = original.clone();
        enrich_review(&home, id, &root, &batch, &mut refs)?;
        Ok(refs)
    };
    let (a, b) = thread::scope(|s| {
        let one = s.spawn(retry);
        let two = s.spawn(retry);
        (one.join().unwrap(), two.join().unwrap())
    });
    let first = a?;
    assert_eq!(first, b?);
    assert!(first[0].hash.is_some() && first[0].commit.is_some());
    let state = fs::read_to_string(home.join(STATE))?;
    for private in ["private_", "fixture-branch", root.to_str().unwrap()] {
        assert!(!state.contains(private));
    }
    fs::write(&file, "fn different() {}")?;
    assert_eq!(retry()?, first);
    assert!(enrich_review(&home, id, &root, b"changed", &mut original.clone()).is_err());
    assert!(enrich_review(&home, id, &home, &batch, &mut original.clone()).is_err());
    validate_review(&home, id, &root, &batch)?;
    bind_hints(&home, id, &batch, true)?;
    complete(&home, id, &batch)?;
    fs::remove_file(&file)?;
    assert_eq!(retry()?, first);
    fs::write(home.join("config.toml"), "[capture]\nenabled=false")?;
    assert!(retry().is_err());
    Ok(())
}

#[cfg(unix)]
#[test]
fn full_review_shares_git_fields_and_replays_at_capacity() -> Result<()> {
    let temp = tempdir()?;
    let home = temp.path().join("home");
    let root = temp.path().join("repo");
    fs::create_dir(&root)?;
    let branch = "feature/long-branch-for-reviewed-capture";
    let mut original = Vec::<anki_domain::Reference>::new();
    for i in 0..16 {
        let path = format!("fixture_{i}.rs");
        fs::write(root.join(&path), format!("fn test_{i}() {{}}"))?;
        original.push(serde_json::from_value(serde_json::json!({"path": path}))?);
    }
    commit_fixture(&root, branch)?;
    let run = |id, input: &[anki_domain::Reference]| -> Result<_> {
        let batch = serde_json::to_vec(&input.chunks(4).collect::<Vec<_>>())?;
        let mut refs = input.to_vec();
        enrich_review(&home, id, &root, &batch, &mut refs)?;
        validate_review(&home, id, &root, &batch)?;
        Ok(refs)
    };
    let start = |session| begin(&home, "codex", session, Some("turn"), &root);
    let id = start("full")?;
    let first = run(id, &original)?;
    let commit = first[0].commit.as_deref().unwrap();
    let mut hashes = std::collections::HashSet::new();
    for r in &first {
        assert_eq!(r.commit.as_deref(), Some(commit));
        assert_eq!(r.branch.as_deref(), Some(branch));
        assert!(hashes.insert(r.hash.as_deref().unwrap()));
    }
    let raw = fs::read_to_string(home.join(STATE))?;
    assert_eq!(raw.matches(branch).count(), 1);
    assert_eq!(raw.matches(commit).count(), 1);
    assert!(!raw.contains("fixture_"));

    let mut explicit = original[..5].to_vec();
    explicit[0].branch = Some(branch.into());
    explicit[1].commit = Some(commit.to_ascii_uppercase());
    explicit[2].hash = Some(format!("sha256:{}", first[2].hash.as_deref().unwrap()));
    explicit[3].branch = Some("different".into());
    let mixed = start("mixed")?;
    let enriched = run(mixed, &explicit)?;
    let mut expected = first[..5].to_vec();
    expected[1].commit.clone_from(&explicit[1].commit);
    expected[2].hash.clone_from(&explicit[2].hash);
    expected[3].clone_from(&explicit[3]);
    assert_eq!(enriched, expected);

    let overflow = start("overflow")?;
    assert_eq!(run(overflow, &original)?, original);
    for r in &original {
        fs::write(root.join(&r.path), "fn changed() {}")?;
    }
    assert_eq!(run(id, &original)?, first);
    assert_eq!(run(mixed, &explicit)?, expected);
    begin(&home, "codex", "full", Some("new"), &root)?;
    assert_eq!(run(overflow, &original)?, original);
    Ok(())
}
