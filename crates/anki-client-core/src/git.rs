//! Bounded checkout evidence for supplied references. Never attach local paths,
//! contents or revisions to read responses, even on a partial check.
mod files;
mod repository;

pub use files::{open_inside, safe_path};
pub use repository::{branch, commit, root};

use anki_domain::{Importance, Reference, validate_capture_metadata};
use files::Evidence;
use repository::Repository;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

const MAX_PATHS: usize = 64;
const CAPTURE_REFS: usize = 16; // Four memories with up to four references each.
// Fixture repositories launch several Git processes in parallel under CI.
// Keep the caller deadline authoritative, including in expiration tests.
const AUTOMATIC: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_millis(200)
};

fn safe(r: &Reference) -> bool {
    r.path.len() <= 1024
        && !r.path.contains('\\')
        && !r.path.split('/').any(|s| s.eq_ignore_ascii_case(".git"))
        && [&r.symbol, &r.branch, &r.commit, &r.hash]
            .into_iter()
            .flatten()
            .all(|s| s.len() <= 256 && !s.trim().is_empty())
        && r.clone().validate_path().is_ok()
        && r.path.trim() == r.path
}

// A checkout snapshot is deliberately scoped to one request. Reusing it across
// turns would hide branch changes and local edits.
struct Checkout {
    repo: Option<Repository>,
    branch: Option<String>,
    files: HashMap<String, Evidence>,
}

#[derive(PartialEq)]
enum Purpose {
    Capture,
    Recall,
    Verify,
}

impl Checkout {
    fn load<'a>(
        cwd: &Path,
        refs: impl Iterator<Item = &'a Reference>,
        deadline: Instant,
        purpose: Purpose,
    ) -> Self {
        let manual = purpose == Purpose::Verify;
        let mut symbols: HashMap<&str, Vec<&str>> = HashMap::new();
        let mut paths = Vec::new();
        let mut claims = Vec::new();
        for r in refs.take(MAX_PATHS) {
            if !safe(r) || (!manual && files::sensitive(&r.path)) {
                continue;
            }
            let names = symbols.entry(&r.path).or_insert_with(|| {
                paths.push(r.path.as_str());
                Vec::new()
            });
            if let Some(symbol) = &r.symbol {
                names.push(symbol);
            }
            if purpose != Purpose::Capture
                && let Some(commit) = r.commit.as_deref()
            {
                claims.push((r.path.as_str(), commit));
            }
        }
        let mut files = HashMap::new();
        if paths.is_empty() || Instant::now() >= deadline || (!manual && !cfg!(unix)) {
            return Self {
                repo: None,
                branch: None,
                files,
            };
        }
        let mut repo = Repository::discover(cwd, deadline);
        let scope = if manual {
            Some((cwd, HashSet::new()))
        } else {
            repo.as_mut().and_then(|r| {
                let paths = r.tracked(&paths)?;
                Some((r.git.root.as_path(), paths))
            })
        };
        if let Some((root, tracked)) = scope {
            let mut budget = if manual {
                256 * 1024 * 1024
            } else {
                4 * 1024 * 1024
            };
            for path in paths {
                if Instant::now() >= deadline {
                    break;
                }
                let evidence = files::read(
                    root,
                    Path::new(path),
                    tracked.contains(path),
                    manual,
                    &symbols[path],
                    &mut budget,
                    deadline,
                );
                files.insert(path.to_owned(), evidence);
            }
        }
        if let Some(repo) = &mut repo {
            repo.cache_recent_ancestors(claims.into_iter().filter_map(|(path, commit)| {
                matches!(
                    files.get(path),
                    Some(Evidence::File { .. } | Evidence::Missing)
                )
                .then_some(commit)
            }));
        }
        // Explicit CLI verification also works before the first commit.
        let branch = if manual && repo.is_none() {
            repository::unborn_branch(cwd, deadline)
        } else {
            repo.as_ref().and_then(|r| r.branch.clone())
        };
        Self {
            repo,
            branch,
            files,
        }
    }

    fn check(&mut self, r: &Reference) -> Check {
        let mut result = Check::default();
        if !safe(r) {
            result.issue(State::Unknown, "missing or unsafe file");
            return result;
        }
        match self.files.get(&r.path) {
            Some(Evidence::File { hash, symbols }) => {
                if let Some(expected) = &r.hash
                    && !same_hash(hash, expected)
                {
                    result.issue(State::Changed, "hash mismatch");
                }
                if let Some(symbol) = &r.symbol {
                    match symbols {
                        Some(found) if !found.contains(symbol) => {
                            result.issue(State::SymbolMissing, "symbol missing")
                        }
                        None => result.issue(State::Unknown, "symbol unavailable"),
                        _ => (),
                    }
                }
            }
            Some(Evidence::Missing) => result.issue(State::Missing, "missing or unsafe file"),
            _ => {
                result.issue(
                    State::Unknown,
                    "file unavailable or verification limit reached",
                );
                return result;
            }
        }
        if let Some(expected) = r.branch.as_deref() {
            match self.branch.as_deref() {
                Some(branch) if branch != expected => {
                    result.issue(State::OtherBranch, "different branch")
                }
                None => result.issue(State::Unknown, "branch unavailable"),
                _ => (),
            }
        }
        if let Some(rev) = r.commit.as_deref() {
            match self.repo.as_mut().and_then(|repo| repo.ancestor(rev)) {
                None => result.issue(State::Unknown, "commit unavailable"),
                Some(false) => result.issue(State::Divergent, "commit not an ancestor"),
                Some(true)
                    if result.state == State::Missing
                        && self
                            .repo
                            .as_mut()
                            .is_some_and(|repo| repo.moved(rev, &r.path)) =>
                {
                    result.state = State::Moved;
                    result.issues[0] = "file moved";
                }
                _ => (),
            }
        }
        if result.state == State::Matches && r.hash.is_none() {
            result.issue(State::Unknown, "no saved file hash to verify contents");
        }
        result
    }
}

fn same_hash(hash: &str, expected: &str) -> bool {
    hash.eq_ignore_ascii_case(expected.strip_prefix("sha256:").unwrap_or(expected))
}

/// Fill only missing evidence for the current checkout. Never mix a historical
/// reference or an explicit conflicting hash with today's branch and commit.
pub fn enrich(cwd: &Path, refs: &mut [Reference]) {
    let deadline = Instant::now() + AUTOMATIC;
    let checkout = Checkout::load(
        cwd,
        refs.iter().take(CAPTURE_REFS),
        deadline,
        Purpose::Capture,
    );
    let Some(repo) = checkout.repo else { return };
    for r in refs.iter_mut().take(CAPTURE_REFS) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(Evidence::File { hash, .. }) = checkout.files.get(&r.path) else {
            continue;
        };
        if r.commit
            .as_ref()
            .is_some_and(|rev| !rev.eq_ignore_ascii_case(&repo.head))
            || r.branch
                .as_ref()
                .is_some_and(|name| Some(name) != repo.branch.as_ref())
            || r.hash
                .as_ref()
                .is_some_and(|expected| !same_hash(hash, expected))
        {
            continue;
        }
        let mut next = r.clone();
        next.hash.get_or_insert_with(|| hash.clone());
        next.commit.get_or_insert_with(|| repo.head.clone());
        let valid = |reference: &Reference| {
            validate_capture_metadata(&[], std::slice::from_ref(reference), Importance::Normal)
                .is_ok()
        };
        if !valid(&next) {
            continue;
        }
        if next.branch.is_none() {
            next.branch = repo.branch.clone();
            if !valid(&next) {
                next.branch = None;
            }
        }
        *r = next;
    }
}

// Order is the precedence of multiple findings within one memory.
#[derive(Default, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    #[default]
    Matches,
    Unknown,
    OtherBranch,
    Divergent,
    Changed,
    SymbolMissing,
    Moved,
    Missing,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Matches => "matches",
            Self::Unknown => "unknown",
            Self::OtherBranch => "other_branch",
            Self::Divergent => "divergent",
            Self::Changed => "changed",
            Self::SymbolMissing => "symbol_missing",
            Self::Moved => "moved",
            Self::Missing => "missing",
        }
    }
}

#[derive(Default)]
struct Check {
    state: State,
    incomplete: bool,
    issues: Vec<&'static str>,
}
impl Check {
    fn issue(&mut self, state: State, message: &'static str) {
        self.incomplete |= state == State::Unknown;
        self.state = self.state.max(state);
        self.issues.push(message);
    }
}

/// Annotate and rank the entire response, preserving original scores for hooks.
pub fn annotate(cwd: &Path, response: &mut Value, deadline: Instant) {
    annotate_in_order(cwd, response, deadline);
    rerank(response);
}

/// Strip server evidence before any fallible checkout work. Keep server order
/// until the caller has selected the hits it can display.
pub fn annotate_in_order(cwd: &Path, response: &mut Value, deadline: Instant) {
    let Some(hits) = response.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    let deadline = deadline.min(Instant::now() + AUTOMATIC);
    let mut batches = Vec::new();
    let mut remaining = MAX_PATHS;
    for (i, hit) in hits.iter_mut().enumerate() {
        let Some(hit) = hit.as_object_mut() else {
            continue;
        };
        hit.remove("checkout");
        let Some(raw) = hit.remove("references") else {
            continue;
        };
        if raw.is_null() || raw.as_array().is_some_and(Vec::is_empty) {
            continue;
        }
        hit.insert("checkout".into(), json!("unknown"));
        if Instant::now() >= deadline || raw.as_array().is_none_or(|v| v.len() > remaining) {
            continue;
        }
        if let Ok(refs) = serde_json::from_value::<Vec<Reference>>(raw) {
            remaining -= refs.len();
            batches.push((i, refs));
        }
    }
    if batches.is_empty() {
        return;
    }
    let mut checkout = Checkout::load(
        cwd,
        batches.iter().flat_map(|(_, refs)| refs),
        deadline,
        Purpose::Recall,
    );
    for (i, refs) in batches {
        if Instant::now() >= deadline {
            break;
        }
        let state = refs
            .iter()
            .map(|r| {
                if Instant::now() >= deadline {
                    State::Unknown
                } else {
                    checkout.check(r).state
                }
            })
            .max()
            .unwrap_or(State::Unknown);
        hits[i]["checkout"] = json!(state.name());
    }
}

/// Apply checkout preferences only among the supplied, locally annotated hits.
pub fn rerank(response: &mut Value) {
    let Some(hits) = response.get_mut("results").and_then(Value::as_array_mut) else {
        return;
    };
    // A small preference among nearby results, never a filter. With no
    // scores, shift a hit by at most one place in the original order.
    let weight = |hit: &Value| match hit.get("checkout").and_then(Value::as_str) {
        Some("matches") => 1.04,
        Some("changed" | "missing" | "symbol_missing" | "divergent") => 0.94,
        Some("other_branch" | "moved") => 0.97,
        _ => 1.0,
    };
    let mut i = 1;
    while i < hits.len() {
        let a = &hits[i - 1];
        let b = &hits[i];
        if weight(a) < weight(b)
            && match (a["score"].as_f64(), b["score"].as_f64()) {
                (Some(x), Some(y)) => x * weight(a) < y * weight(b),
                _ => true,
            }
        {
            hits.swap(i - 1, i);
            i += 1;
        }
        i += 1;
    }
}

/// Explicit CLI verification also supports untracked and non-Git project files.
pub fn verify(root: &Path, id: &str, refs: &[crate::Reference]) -> Value {
    let refs: Vec<_> = refs
        .iter()
        .map(|r| Reference {
            path: r.path.clone(),
            symbol: r.symbol.clone(),
            branch: r.branch.clone(),
            commit: r.commit.clone(),
            hash: r.hash.clone(),
        })
        .collect();
    let mut checkout = Checkout::load(
        root,
        refs.iter(),
        Instant::now() + Duration::from_secs(10),
        Purpose::Verify,
    );
    let mut stale = 0;
    let mut incomplete = 0;
    let reports: Vec<_> = refs
        .iter()
        .map(|r| {
            let check = checkout.check(r);
            let outdated = check.state > State::Unknown;
            incomplete += usize::from(check.incomplete);
            stale += usize::from(outdated);
            json!({
                "path":r.path,
                "stale":outdated,
                "incomplete":check.incomplete,
                "issues":check.issues,
                "checkout":check.state.name(),
            })
        })
        .collect();
    json!({"id":id,"checked":reports.len(),"stale":stale,"incomplete":incomplete,"references":reports})
}

#[cfg(test)]
mod tests;
