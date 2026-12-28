//! Local Git plumbing only. Bound the number of children and their combined output.
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    env,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

// Do not search inherited PATH: even an absolute entry can be a symlink
// into the checkout. These plumbing commands are built into Git.
#[cfg(unix)]
const GIT_BINARIES: &[&str] = &[
    // Avoid the xcrun launcher on the hook's critical path.
    #[cfg(target_os = "macos")]
    "/Library/Developer/CommandLineTools/usr/bin/git",
    #[cfg(target_os = "macos")]
    "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
    "/usr/bin/git",
    "/bin/git",
    "/usr/local/bin/git",
    "/opt/homebrew/bin/git",
    "/run/current-system/sw/bin/git",
];
#[cfg(not(unix))]
const GIT_BINARIES: &[&str] = &[
    r"C:\Program Files\Git\cmd\git.exe",
    r"C:\Program Files\Git\bin\git.exe",
];

fn executable(cwd: &Path) -> Option<PathBuf> {
    let cwd = cwd.canonicalize().ok()?;
    let root = cwd
        .ancestors()
        .find(|p| p.join(".git").symlink_metadata().is_ok())
        .unwrap_or(&cwd);
    GIT_BINARIES
        .iter()
        .filter_map(|path| Path::new(path).canonicalize().ok())
        .find(|path| path.is_file() && !path.starts_with(root))
}

pub(super) struct Git {
    pub root: PathBuf,
    binary: Option<PathBuf>,
    pub deadline: Instant,
    remaining: usize,
    output: usize,
}

impl Git {
    const PROCESS_LIMIT: usize = 8;

    #[cfg(all(test, unix))]
    pub fn commands_used(&self) -> usize {
        Self::PROCESS_LIMIT - self.remaining
    }

    pub fn new(root: PathBuf, deadline: Instant) -> Self {
        Self {
            binary: executable(&root),
            root,
            deadline,
            remaining: Self::PROCESS_LIMIT,
            output: 256 * 1024,
        }
    }

    fn run(&mut self, args: &[&str]) -> Option<(i32, Vec<u8>)> {
        if self.remaining == 0 || self.output == 0 || Instant::now() >= self.deadline {
            return None;
        }
        self.remaining -= 1;
        let binary = self.binary.as_ref()?;
        let path = env::join_paths([binary.parent()?]).ok()?;
        let mut child = Command::new(binary)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", path)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args([
                "--no-pager",
                "--literal-pathspecs",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.untrackedCache=false",
            ])
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let limit = self.output;
        let mut pipe = child.stdout.take()?.take(limit as u64 + 1);
        let (tx, rx) = mpsc::channel();
        let result = (|| {
            thread::Builder::new()
                .spawn(move || {
                    let mut out = Vec::new();
                    if pipe.read_to_end(&mut out).is_ok() {
                        let _ = tx.send(out);
                    }
                })
                .ok()?;
            let out = rx
                .recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
                .ok()?;
            if out.len() > limit {
                return None;
            }
            self.output -= out.len();
            while Instant::now() < self.deadline {
                if let Some(status) = child.try_wait().ok()? {
                    return Some((status.code()?, out));
                }
                thread::sleep(Duration::from_millis(1));
            }
            None
        })();
        if result.is_none() {
            self.remaining = 0;
            let _ = child.kill();
            let _ = child.wait();
        }
        result
    }

    fn output(&mut self, args: &[&str]) -> Option<Vec<u8>> {
        let (status, out) = self.run(args)?;
        (status == 0).then_some(out)
    }
}

pub(super) fn oid(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|c| c.is_ascii_hexdigit())
}

fn text(args: &[&str]) -> Result<String> {
    text_in(&env::current_dir()?, args)
}

fn text_in(cwd: &Path, args: &[&str]) -> Result<String> {
    let mut git = Git::new(cwd.to_owned(), Instant::now() + Duration::from_secs(2));
    let bytes = git
        .output(args)
        .context("Git could not resolve reference")?;
    Ok(String::from_utf8(bytes)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

/// Resolve explicit CLI options only. Never accept arbitrary revision expressions.
pub fn commit(value: &str) -> Result<String> {
    let rev = if value == "current" { "HEAD" } else { value };
    ensure!(
        rev == "HEAD" || oid(rev),
        "expected HEAD, current, or a hexadecimal Git commit"
    );
    text(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{rev}^{{commit}}"),
    ])
}

pub fn branch(value: Option<String>) -> Result<Option<String>> {
    match value.as_deref() {
        Some("current") => Ok(Some(
            text(&["symbolic-ref", "--short", "HEAD"]).context("no current Git branch")?,
        )),
        _ => Ok(value),
    }
}

pub fn root() -> Result<PathBuf> {
    root_in(&env::current_dir()?)
}

pub(super) fn root_in(cwd: &Path) -> Result<PathBuf> {
    let cwd = cwd.canonicalize()?;
    // core.worktree can point to an ancestor. Only a physical checkout
    // boundary may authorize CLI file access, even if Git reports a wider one.
    for dir in cwd.ancestors() {
        let marker = match dir.join(".git").symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(marker.is_dir() || marker.is_file(), "invalid Git marker");
        let reported = text_in(&cwd, &["rev-parse", "--show-toplevel"])?;
        ensure!(
            Path::new(&reported) == dir,
            "Git root disagrees with checkout"
        );
        return Ok(dir.to_owned());
    }
    Ok(cwd
        .ancestors()
        .find(|p| p.join(".anki.toml").is_file())
        .unwrap_or(&cwd)
        .to_owned())
}

pub(super) fn unborn_branch(root: &Path, deadline: Instant) -> Option<String> {
    root.join(".git").symlink_metadata().ok()?;
    let out = Git::new(root.to_owned(), deadline).output(&["symbolic-ref", "--short", "HEAD"])?;
    Some(String::from_utf8(out).ok()?.trim_end().to_owned())
}

pub(super) struct Repository {
    pub git: Git,
    pub head: String,
    pub branch: Option<String>,
    shallow: bool,
    ancestry: HashMap<String, Option<bool>>,
    moves: Option<(String, HashSet<String>)>,
}

impl Repository {
    pub fn discover(cwd: &Path, deadline: Instant) -> Option<Self> {
        if Instant::now() >= deadline || !cwd.is_absolute() {
            return None;
        }
        let cwd = cwd.canonicalize().ok()?;
        let root = crate::capture::inspection_root(&cwd)?;
        let mut git = Git::new(root.to_owned(), deadline);
        let output = git.output(&[
            "rev-parse",
            "--show-toplevel",
            "--is-shallow-repository",
            "HEAD",
            "--symbolic-full-name",
            "HEAD",
            "--",
        ])?;
        let mut lines = std::str::from_utf8(&output).ok()?.lines();
        if Path::new(lines.next()?) != root {
            return None;
        }
        let shallow = lines.next()? != "false";
        let head = lines.next()?;
        if !matches!(head.len(), 40 | 64) || !oid(head) {
            return None;
        }
        let branch = lines.next()?.strip_prefix("refs/heads/").map(str::to_owned);
        Some(Self {
            git,
            head: head.to_owned(),
            branch,
            shallow,
            ancestry: HashMap::new(),
            moves: None,
        })
    }

    // One literal, path-limited index lookup for the whole batch. A symlink,
    // submodule, directory prefix or unmerged stage does not count as a file.
    pub fn tracked(&mut self, paths: &[&str]) -> Option<HashSet<String>> {
        if paths.is_empty() {
            return None;
        }
        let mut args = vec!["ls-files", "--stage", "-z", "--"];
        args.extend_from_slice(paths);
        let out = self.git.output(&args)?;
        let mut tracked = HashSet::new();
        for row in out.split(|b| *b == 0) {
            let Ok(row) = std::str::from_utf8(row) else {
                continue;
            };
            if let Some((info, path)) = row.split_once('\t')
                && info.ends_with(" 0")
                && info.starts_with("100")
                && paths.contains(&path)
            {
                tracked.insert(path.to_owned());
            }
        }
        Some(tracked)
    }

    // A bounded walk can only prove membership. Leave misses uncached so
    // merge-base still decides older, unrelated or unavailable revisions.
    pub fn cache_recent_ancestors<'a>(&mut self, claims: impl Iterator<Item = &'a str>) {
        if self.shallow {
            return;
        }
        let wanted: HashSet<_> = claims
            .filter(|rev| {
                rev.len() == self.head.len() && oid(rev) && !self.head.eq_ignore_ascii_case(rev)
            })
            .map(str::to_ascii_lowercase)
            .collect();
        if wanted.len() < 2 {
            return;
        }
        let Some(ids) = self.git.output(&[
            "rev-list",
            "--max-count=64",
            "--no-abbrev-commit",
            &self.head,
            "--",
        ]) else {
            return;
        };
        let Ok(ids) = std::str::from_utf8(&ids) else {
            return;
        };
        for id in ids.lines() {
            if wanted.contains(id) {
                self.ancestry.insert(id.to_owned(), Some(true));
            }
        }
    }

    pub fn ancestor(&mut self, rev: &str) -> Option<bool> {
        if !oid(rev) {
            return None;
        }
        if self.head.eq_ignore_ascii_case(rev) {
            return Some(true);
        }
        *self
            .ancestry
            .entry(rev.to_ascii_lowercase())
            .or_insert_with(|| {
                match self
                    .git
                    .run(&["merge-base", "--is-ancestor", rev, &self.head])?
                    .0
                {
                    0 => Some(true),
                    1 if !self.shallow => Some(false),
                    _ => None,
                }
            })
    }

    // At most one tree comparison per response, and exact blob moves only.
    pub fn moved(&mut self, rev: &str, path: &str) -> bool {
        if !oid(rev) || rev == self.head {
            return false;
        }
        let (from, paths) = self.moves.get_or_insert_with(|| {
            let out = self
                .git
                .output(&[
                    "diff-tree",
                    "--no-commit-id",
                    "-r",
                    "--no-ext-diff",
                    "--no-textconv",
                    "-M100%",
                    "--name-status",
                    "-z",
                    rev,
                    &self.head,
                    "--",
                ])
                .unwrap_or_default();
            let mut rows = out.split(|b| *b == 0);
            let mut paths = HashSet::new();
            while let (Some(status), Some(old)) = (rows.next(), rows.next()) {
                if status == b"R100"
                    && rows.next().is_some()
                    && let Ok(old) = std::str::from_utf8(old)
                {
                    paths.insert(old.to_owned());
                }
            }
            (rev.to_owned(), paths)
        });
        rev == from && paths.contains(path)
    }
}
