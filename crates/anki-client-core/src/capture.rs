//! Local capture policy and short-lived receipts shared by hooks and MCP.
use crate::{AutomationMode, Config, FileKind, check_home, project_in, read_local};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

mod enrichment;
pub use enrichment::enrich_review;

pub fn enabled(home: &Path) -> Result<bool> {
    Ok(mode(home)? != AutomationMode::Off)
}

/// Effective policy, including the legacy master opt-out.
pub fn mode(home: &Path) -> Result<AutomationMode> {
    let config = Config::load(home)?;
    let mode = if config.capture.enabled {
        config.automation.mode
    } else {
        AutomationMode::Off
    };
    // A user may opt back in by deleting the config entirely. Revoke existing
    // receipts on observed opt-out, without creating any state on a new home.
    if mode == AutomationMode::Off
        && home
            .join(STATE)
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 2)
    {
        let _ = update(home, None, |reviews, _| {
            reviews.clear();
            Ok(())
        });
    }
    Ok(mode)
}

// Inspect only metadata for the Git directory and its HEAD. Never read
// HEAD contents, config, or remotes from a repository or worktree.
fn has_head(dir: &Path) -> bool {
    dir.symlink_metadata().is_ok_and(|m| m.is_dir())
        && dir
            .join("HEAD")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
}

// Git stores relative pointers relative to the file containing them. Reject
// network paths and symlinks before following any untrusted path component.
fn git_pointer(file: &Path, prefix: &str) -> Result<Option<PathBuf>> {
    let Some(raw) =
        read_local(file, FileKind::GitMarker).map_err(|_| anyhow::anyhow!("invalid Git marker"))?
    else {
        return Ok(None);
    };
    let Some(target) = raw.trim_end_matches(['\r', '\n']).strip_prefix(prefix) else {
        return Ok(None);
    };
    if target.trim().is_empty()
        || target.chars().any(char::is_control)
        || target.contains("://")
        || target.starts_with("//")
        || target.starts_with(r"\\")
    {
        return Ok(None);
    }
    let path = file.parent().context("invalid Git marker")?.join(target);
    let mut checked = PathBuf::new();
    for component in path.components() {
        checked.push(component);
        if !checked.symlink_metadata().is_ok_and(|m| !m.is_symlink()) {
            return Ok(None);
        }
    }
    Ok(path.canonicalize().ok())
}

struct Checkout<'a> {
    root: &'a Path,
    main: Option<PathBuf>,
    admin: Option<PathBuf>,
}

impl Checkout<'_> {
    // HEAD-only fixtures and unmatched gitfiles can still supply a local
    // basename, but cannot authorize automatic repository inspection.
    fn repository_dir(&self) -> Option<PathBuf> {
        let common = match &self.admin {
            Some(_) => self.main.as_ref()?.join(".git"),
            None => self.root.join(".git"),
        };
        ["objects", "refs"]
            .iter()
            .all(|name| {
                common
                    .join(name)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_dir())
            })
            .then_some(common)
    }
}

// A gitfile can also represent a submodule or separate Git directory.
// Only a reciprocal .git/worktrees/<id> registration can share a project.
fn main_checkout(admin: &Path, marker: &Path) -> Result<Option<PathBuf>> {
    let Some(common) = admin
        .parent()
        .filter(|p| p.ends_with(".git/worktrees"))
        .and_then(Path::parent)
    else {
        return Ok(None);
    };
    if !has_head(common)
        || git_pointer(&admin.join("commondir"), "")?.as_deref() != Some(common)
        || git_pointer(&admin.join("gitdir"), "")?.as_deref() != Some(marker)
    {
        return Ok(None);
    }
    Ok(common.parent().map(Path::to_owned))
}

// An invalid inner marker must not silently select an enclosing repository.
fn git_root(cwd: &Path) -> Result<Option<Checkout<'_>>> {
    for root in cwd.ancestors() {
        let marker = root.join(".git");
        let meta = match marker.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let (main, admin) = if meta.is_dir() && has_head(&marker) {
            (None, None)
        } else if meta.is_file()
            && let Some(admin) = git_pointer(&marker, "gitdir: ")?
            && has_head(&admin)
        {
            (main_checkout(&admin, &marker)?, Some(admin))
        } else {
            return Ok(None);
        };
        return Ok(Some(Checkout { root, main, admin }));
    }
    Ok(None)
}

/// Return the checkout itself for automatic Git operations from a canonical cwd.
/// A separate common directory is only valid on the verified worktree side.
pub(crate) fn inspection_root(cwd: &Path) -> Option<PathBuf> {
    let repo = git_root(cwd).ok()??;
    let common = repo.repository_dir()?;
    if !matches!(common.join("commondir").symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
    {
        return None;
    }
    for dir in std::iter::once(&common).chain(repo.admin.as_ref()) {
        for name in ["config", "config.worktree", "index"] {
            match dir.join(name).symlink_metadata() {
                Ok(meta) if meta.is_file() => (),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                _ => return None,
            }
        }
    }
    Some(repo.root.to_owned())
}

/// Only the verified main checkout itself may supply a fallback link.
pub(crate) fn worktree_project(start: &Path) -> Result<Option<String>> {
    let Some(main) = git_root(&start.canonicalize()?)?.and_then(|repo| repo.main) else {
        return Ok(None);
    };
    let Some(raw) = read_local(&main.join(".anki.toml"), FileKind::Project)
        .map_err(|_| anyhow::anyhow!("invalid main checkout project link"))?
    else {
        return Ok(None);
    };
    let file: crate::ProjectFile =
        toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid main checkout project link"))?;
    crate::segment(&file.project.id)?;
    Ok(Some(file.project.id))
}

/// Callers resolve explicit project links first. Only the safe basename may
/// leave the machine, never a path or the contents of a worktree marker.
pub fn project_name(cwd: &Path) -> Result<Option<String>> {
    let cwd = cwd.canonicalize()?;
    let Some(repo) = git_root(&cwd)? else {
        return Ok(None);
    };
    let root = repo.main.as_deref().unwrap_or(repo.root);
    let Some(name) = root.file_name().and_then(|n| n.to_str()) else {
        return Ok(None);
    };
    Ok(anki_domain::validate_capture_project_name(name)
        .ok()
        .map(|_| name.to_owned()))
}

const STATE: &str = "capture-reviews.json";
const LOCK: &str = "capture-reviews.lock";
const MAX_REVIEWS: usize = 64;
const PENDING_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const RECEIPT_TTL: Duration = Duration::from_secs(30 * 60);

/// Only reported when the requested receipt still exists in the same scope.
#[derive(Debug)]
pub struct ReviewExpired;

impl std::fmt::Display for ReviewExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Capture review expired. Continue the task without retrying.")
    }
}

impl std::error::Error for ReviewExpired {}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum Status {
    Preparing,
    Pending,
    // Local "no durable facts" answer awaiting the first Stop, never a send.
    Skipped,
    Reminded,
    Complete,
    Superseded,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    id: Uuid,
    session: String,
    turn: Option<String>,
    scope: String,
    // Start of the current window. Keep the existing on-disk field name.
    created: SystemTime,
    status: Status,
    // Keep only the prompt signal, and only while a local skip could need it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recheck: bool,
    batch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    send_hints: Option<bool>,
    // None also covers older reservations that sent the original batch.
    // An empty vector marks a pending enrichment, before any send.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git: Option<Vec<enrichment::Generated>>,
    // Older clients left a pending assignment after capture. Never reissue it.
    #[serde(default, rename = "maintenance", skip_serializing)]
    legacy_assignment: bool,
}

impl Review {
    fn awaiting_first_use(&self) -> bool {
        self.status == Status::Pending && self.batch.is_none()
    }

    fn ttl(&self) -> Duration {
        // A delayed named prompt must not displace a newer pending turn.
        if self.awaiting_first_use() || self.status == Status::Superseded {
            PENDING_TTL
        } else {
            RECEIPT_TTL
        }
    }

    // Switch to the short retry window exactly once, under the receipt lock.
    // The first reservation binds a batch and Stop changes the status.
    fn start_retry_window(&mut self, now: SystemTime) {
        if self.awaiting_first_use() {
            self.created = now;
        }
    }

    fn valid(&self) -> bool {
        let is_digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        !self.id.is_nil()
            && is_digest(&self.session)
            && self.turn.as_deref().is_none_or(is_digest)
            && is_digest(&self.scope)
            && self.batch.as_deref().is_none_or(is_digest)
            && (self.status != Status::Skipped || (self.git.is_none() && self.send_hints.is_none()))
            && self.git.as_ref().is_none_or(|fields| {
                self.batch.is_some()
                    && fields.len() <= 16
                    && fields.iter().all(enrichment::Generated::valid)
            })
            && (self.batch.is_some()
                || (!self.legacy_assignment
                    && !matches!(self.status, Status::Complete | Status::Skipped)))
    }
}

fn digest(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hex::encode(hash.finalize())
}

fn scope(cwd: &Path) -> Result<String> {
    let cwd = cwd.canonicalize()?;
    ensure!(cwd.is_dir(), "invalid review directory");
    let repo = git_root(&cwd)?;
    if let Some(id) = project_in(&cwd)? {
        // A project link can span clones, but review evidence belongs to one checkout.
        if let Some(repo) =
            repo.filter(|repo| repo.main.is_some() || repo.repository_dir().is_some())
        {
            return Ok(digest(&[
                b"worktree",
                id.as_bytes(),
                repo.root.as_os_str().as_encoded_bytes(),
            ]));
        }
        return Ok(digest(&[b"project", id.as_bytes()]));
    }
    // A non-repository directory is only a local nonce boundary. It can never
    // be used to select a project for a write.
    let (kind, path) = match repo {
        Some(repo) => ("git", repo.root),
        None => ("directory", cwd.as_path()),
    };
    Ok(digest(&[
        kind.as_bytes(),
        path.as_os_str().as_encoded_bytes(),
    ]))
}

fn identity(
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
) -> Result<(String, Option<String>)> {
    for value in [Some(provider), Some(session_id), turn_id]
        .into_iter()
        .flatten()
    {
        ensure!(
            !value.trim().is_empty() && value.len() <= 1024,
            "invalid review identity"
        );
    }
    Ok((
        digest(&[provider.as_bytes(), session_id.as_bytes()]),
        turn_id.map(|turn| digest(&[turn.as_bytes()])),
    ))
}

fn lock(home: &Path) -> Result<fs::File> {
    check_home(home)?;
    let mut dir = fs::DirBuilder::new();
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        dir.mode(0o700);
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    dir.recursive(true).create(home)?;
    check_home(home)?;
    let path = home.join(LOCK);
    match path.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "unsafe review lock"),
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    let file = options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "unsafe review lock");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0 && meta.nlink() == 1,
            "unsafe review lock"
        );
    }
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_millis(75) => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn edit<T>(home: &Path, run: impl FnOnce(&mut Vec<Review>, SystemTime) -> Result<T>) -> Result<T> {
    ensure!(enabled(home)?, "automatic capture disabled");
    update(home, None, run)
}

fn update<T>(
    home: &Path,
    requested: Option<(Uuid, &str)>,
    run: impl FnOnce(&mut Vec<Review>, SystemTime) -> Result<T>,
) -> Result<T> {
    let _guard = lock(home)?;
    let path = home.join(STATE);
    let raw = read_local(&path, FileKind::Receipts)?;
    let mut reviews: Vec<Review> = serde_json::from_str(raw.as_deref().unwrap_or("[]"))?;
    ensure!(reviews.len() <= MAX_REVIEWS, "oversized review state");
    ensure!(reviews.iter().all(Review::valid), "invalid review state");
    // Fail closed on receipts predating a configuration change, including
    // disabling and later re-enabling capture within a turn.
    let now = SystemTime::now();
    let changed = match home.join("config.toml").symlink_metadata() {
        Ok(meta) => meta.modified()?,
        Err(e) if e.kind() == ErrorKind::NotFound => UNIX_EPOCH,
        Err(e) => return Err(e.into()),
    };
    for review in reviews.iter_mut().filter(|r| r.legacy_assignment) {
        review.status = Status::Superseded;
    }
    let mut expired = false;
    reviews.retain(|r| {
        let Ok(age) = now.duration_since(r.created) else {
            return false;
        };
        if r.created < changed {
            return false;
        }
        if age < r.ttl() {
            return true;
        }
        expired |= requested == Some((r.id, r.scope.as_str()))
            && !matches!(r.status, Status::Preparing | Status::Superseded);
        false
    });
    ensure!(!expired, ReviewExpired);
    let result = run(&mut reviews, now)?;
    // Prefer dropping old turn markers over a different session's pending save.
    if reviews.len() > MAX_REVIEWS {
        let oldest = reviews
            .iter()
            .position(|r| r.status == Status::Superseded)
            .unwrap_or(0);
        reviews.remove(oldest);
    }
    let updated = serde_json::to_string(&reviews)?;
    if updated != raw.as_deref().unwrap_or("[]") {
        ensure!(updated.len() <= 32 * 1024, "oversized review state");
        let mut pending = NamedTempFile::new_in(home)?;
        pending.write_all(updated.as_bytes())?;
        pending.flush()?;
        pending.persist(path)?;
    }
    Ok(result)
}

fn retire(reviews: &mut Vec<Review>, session: &str) {
    reviews.retain(|r| r.session != session || r.turn.is_some());
    for r in reviews.iter_mut().filter(|r| r.session == session) {
        r.status = Status::Superseded;
        r.recheck = false;
        r.git = None;
    }
}

/// Reserve a generation before any network wait. An offline prompt must
/// supersede the previous turn but cannot itself authorize a save or Stop.
pub fn prepare_prompt(
    home: &Path,
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
    cwd: Option<&Path>,
) -> Result<Option<Uuid>> {
    let scope = cwd
        .filter(|dir| dir.is_absolute())
        .and_then(|dir| scope(dir).ok());
    start(
        home,
        provider,
        session_id,
        turn_id,
        scope,
        Status::Preparing,
    )
}

/// Activate only the generation that started this request. A late response
/// must never create a new review or supersede a later prompt.
pub fn activate_prompt(home: &Path, id: Uuid, cwd: &Path, recheck: bool) -> Result<()> {
    let scope = scope(cwd)?;
    edit(home, |reviews, _| {
        let review = reviews
            .iter_mut()
            .find(|r| r.id == id && r.status == Status::Preparing && r.scope == scope)
            .context("stale prompt")?;
        review.status = Status::Pending;
        review.recheck = recheck;
        Ok(())
    })
}

/// Rotate at every prompt without a turn ID. Keep old named turns as bounded
/// tombstones so a delayed retry cannot reactivate a superseded review.
pub fn begin(
    home: &Path,
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
    cwd: &Path,
) -> Result<Uuid> {
    start(
        home,
        provider,
        session_id,
        turn_id,
        Some(scope(cwd)?),
        Status::Pending,
    )?
    .context("stale review")
}

fn start(
    home: &Path,
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
    scope: Option<String>,
    initial: Status,
) -> Result<Option<Uuid>> {
    let (session, turn) = identity(provider, session_id, turn_id)?;
    edit(home, |reviews, now| {
        if turn.is_some()
            && let Some(previous) = reviews
                .iter()
                .find(|r| r.session == session && r.turn == turn)
        {
            let retry = match initial {
                Status::Preparing => previous.status == Status::Preparing,
                _ => !matches!(previous.status, Status::Preparing | Status::Superseded),
            };
            return Ok((retry && Some(&previous.scope) == scope.as_ref()).then_some(previous.id));
        }
        retire(reviews, &session);
        let Some(scope) = scope else {
            return Ok(None);
        };
        let id = Uuid::new_v4();
        reviews.push(Review {
            id,
            session,
            turn,
            scope,
            created: now,
            status: initial,
            recheck: false,
            batch: None,
            send_hints: None,
            git: None,
            legacy_assignment: false,
        });
        Ok(Some(id))
    })
}

fn current(reviews: &mut [Review], id: Uuid) -> Result<&mut Review> {
    reviews
        .iter_mut()
        .find(|r| r.id == id && !matches!(r.status, Status::Preparing | Status::Superseded))
        .context("invalid or expired review")
}

/// Bind a local skip in one transaction. Its digest cannot match a reservation
/// for a save or a focus hint, even after an interrupted network request.
pub fn skip_review(
    home: &Path,
    review_id: Uuid,
    cwd: &Path,
    reason: &[u8],
    reconsider: bool,
) -> Result<()> {
    let scope = scope(cwd)?;
    let hash = digest(&[b"skip", reason]);
    ensure!(enabled(home)?, "automatic capture disabled");
    update(home, Some((review_id, &scope)), |reviews, now| {
        let review = current(reviews, review_id)?;
        ensure!(review.scope == scope, "review scope mismatch");
        if let Some(reserved) = &review.batch {
            ensure!(reserved == &hash, "review batch mismatch");
            return Ok(());
        }
        review.start_retry_window(now);
        review.batch = Some(hash);
        review.status = if reconsider && review.status == Status::Pending {
            Status::Skipped
        } else {
            review.recheck = false;
            Status::Complete
        };
        Ok(())
    })
}

/// Reserve the digest under the same lock as completion. An interrupted save
/// can retry identical bytes, but a reservation alone never satisfies Stop.
pub fn validate_review(home: &Path, review_id: Uuid, cwd: &Path, batch: &[u8]) -> Result<()> {
    reserve_review(home, review_id, cwd, batch, false).map(|_| ())
}

fn reserve_review(
    home: &Path,
    review_id: Uuid,
    cwd: &Path,
    batch: &[u8],
    enrich: bool,
) -> Result<Option<Vec<enrichment::Generated>>> {
    let scope = scope(cwd)?;
    let hash = digest(&[batch]);
    ensure!(enabled(home)?, "automatic capture disabled");
    update(home, Some((review_id, &scope)), |reviews, now| {
        let review = current(reviews, review_id)?;
        ensure!(review.scope == scope, "review scope mismatch");
        if let Some(reserved) = &review.batch {
            ensure!(reserved == &hash, "review batch mismatch");
        } else {
            ensure!(
                review.status != Status::Complete,
                "missing review reservation"
            );
            review.start_retry_window(now);
            review.recheck = false;
            review.batch = Some(hash);
            review.git = enrich.then(Vec::new);
        }
        ensure!(
            enrich || !review.git.as_ref().is_some_and(Vec::is_empty),
            "pending review enrichment"
        );
        Ok(review.git.clone())
    })
}

/// Pin the negotiated payload for this idempotency key, including retries
/// after a restart or a change in server capabilities. Store no hint IDs.
pub fn bind_hints(home: &Path, review_id: Uuid, batch: &[u8], supported: bool) -> Result<bool> {
    let hash = digest(&[batch]);
    edit(home, |reviews, _| {
        let review = current(reviews, review_id)?;
        ensure!(
            review.batch.as_ref() == Some(&hash),
            "review batch mismatch"
        );
        Ok(*review.send_hints.get_or_insert(supported))
    })
}

/// Record success only for the exact current nonce and reserved batch.
pub fn complete(home: &Path, review_id: Uuid, batch: &[u8]) -> Result<()> {
    let hash = digest(&[batch]);
    edit(home, |reviews, _| {
        let review = current(reviews, review_id)?;
        ensure!(
            review.batch.as_ref() == Some(&hash),
            "review batch mismatch"
        );
        review.status = Status::Complete;
        Ok(())
    })
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reminder {
    pub id: Uuid,
    pub reconsidering: bool,
}

impl Reminder {
    /// Stop waits for a status response after consuming its reminder.
    /// Ignore that response if a new turn or a save has intervened.
    pub fn is_current(&self, home: &Path, cwd: &Path) -> Result<bool> {
        if !enabled(home)? {
            return Ok(false);
        }
        let scope = scope(cwd)?;
        update(home, None, |reviews, _| {
            Ok(reviews
                .iter()
                .any(|r| r.id == self.id && r.scope == scope && r.status == Status::Reminded))
        })
    }
}

pub fn request_review(
    home: &Path,
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
) -> Result<Option<Uuid>> {
    Ok(take_reminder(home, provider, session_id, turn_id, None, false)?.map(|r| r.id))
}

/// Atomically consume this turn's only reminder.
pub fn request_reminder(
    home: &Path,
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
    cwd: &Path,
    reported_changes: bool,
) -> Result<Option<Reminder>> {
    take_reminder(
        home,
        provider,
        session_id,
        turn_id,
        Some(scope(cwd)?),
        reported_changes,
    )
}

fn take_reminder(
    home: &Path,
    provider: &str,
    session_id: &str,
    turn_id: Option<&str>,
    scope: Option<String>,
    reported_changes: bool,
) -> Result<Option<Reminder>> {
    let (session, turn) = identity(provider, session_id, turn_id)?;
    let mode = mode(home)?;
    ensure!(mode != AutomationMode::Off, "automatic capture disabled");
    update(home, None, |reviews, now| {
        let Some(review) = reviews
            .iter_mut()
            .find(|r| {
                r.session == session
                    && r.turn == turn
                    && matches!(r.status, Status::Pending | Status::Skipped)
            })
            .filter(|r| scope.as_ref().is_none_or(|expected| expected == &r.scope))
        else {
            return Ok(None);
        };
        let reconsidering = review.status == Status::Skipped;
        if reconsidering {
            if !review.recheck && !reported_changes {
                review.status = Status::Complete;
                return Ok(None);
            }
            // Only a local skip may get a new ID. A late retry of the first
            // answer cannot consume the follow-up or extend its deadline.
            review.id = Uuid::new_v4();
            review.batch = None;
        } else {
            review.start_retry_window(now);
        }
        review.recheck = false;
        review.status = Status::Reminded;
        Ok(Some(Reminder {
            id: review.id,
            reconsidering,
        }))
    })
}

#[cfg(test)]
mod tests;
