//! Local-only reference processing. No file contents leave this module.
use anki_client::Reference;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::File,
    io::{self, BufRead, BufReader},
    path::{Component, Path, PathBuf},
    process::Command,
};

fn git(args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .context("run git")?;
    ensure!(
        out.status.success(),
        "Git could not resolve {}",
        args.last().unwrap_or(&"reference")
    );
    Ok(String::from_utf8(out.stdout)?.trim_end().to_owned())
}

fn root() -> Result<PathBuf> {
    let dir = match git(&["rev-parse", "--show-toplevel"]) {
        Ok(dir) => PathBuf::from(dir),
        Err(_) => {
            let cwd = env::current_dir()?;
            cwd.ancestors()
                .find(|p| p.join(".anki.toml").is_file())
                .unwrap_or(&cwd)
                .to_owned()
        }
    };
    Ok(dir.canonicalize()?)
}

pub fn branch(value: Option<String>) -> Result<Option<String>> {
    match value.as_deref() {
        Some("current") => Ok(Some(
            git(&["symbolic-ref", "--short", "HEAD"]).context("no current Git branch")?,
        )),
        _ => Ok(value),
    }
}

fn commit(value: &str) -> Result<String> {
    let rev = if value == "current" { "HEAD" } else { value };
    ensure!(
        rev == "HEAD" || valid_oid(rev),
        "expected HEAD, current, or a hexadecimal Git commit"
    );
    git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{rev}^{{commit}}"),
    ])
}

fn valid_oid(rev: &str) -> bool {
    matches!(rev.len(), 7..=64) && rev.bytes().all(|c| c.is_ascii_hexdigit())
}

// Open one component at a time relative to the already-open directory.
// A symlink swap must not redirect verification to a different file.
fn open_inside(root: &Path, path: &Path) -> Result<File> {
    ensure!(safe_path(path), "unsafe path");
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open, openat};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut fd = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let flags = if parts.peek().is_some() {
                flags | OFlags::DIRECTORY
            } else {
                flags
            };
            fd = openat(fd, part.as_os_str(), flags, Mode::empty())?;
        }
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        let resolved = root.join(path).canonicalize()?;
        ensure!(resolved.starts_with(root), "outside project");
        File::open(resolved)?
    };
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

fn digest(mut file: &File) -> Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut file, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

fn relative<'a>(file: &'a Path, root: &Path) -> Result<&'a str> {
    file.strip_prefix(root)
        .context("file outside repository or project")?
        .to_str()
        .context("non-UTF-8 path")
}

pub fn query_path(value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value else { return Ok(None) };
    let path = Path::new(&value);
    if path.exists() {
        return Ok(Some(relative(&path.canonicalize()?, &root()?)?.to_owned()));
    }
    ensure!(
        safe_path(path),
        "expected a relative file path within the project"
    );
    Ok(Some(value))
}

fn safe_path(file: &Path) -> bool {
    !file.as_os_str().is_empty()
        && file
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

pub fn references(
    files: Vec<PathBuf>,
    symbol: Option<String>,
    branch_name: Option<String>,
    revision: Option<String>,
) -> Result<Vec<Reference>> {
    let root = root()?;
    let branch = branch(branch_name)?;
    let commit = revision.as_deref().map(commit).transpose()?;
    files
        .into_iter()
        .map(|file| {
            let file = file
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", file.display()))?;
            let path = relative(&file, &root)?;
            let hash = digest(&open_inside(&root, Path::new(path))?)?;
            Ok(Reference {
                path: path.to_owned(),
                symbol: symbol.clone(),
                branch: branch.clone(),
                commit: commit.clone(),
                hash: Some(hash),
            })
        })
        .collect()
}

fn check(root: &Path, r: &Reference) -> Result<Vec<&'static str>> {
    let path = Path::new(&r.path);
    let mut file = open_inside(root, path).context("missing or unsafe file")?;
    let mut issues = Vec::new();
    if let Some(expected) = &r.hash
        && digest(&file)? != expected.strip_prefix("sha256:").unwrap_or(expected)
    {
        issues.push("hash mismatch");
    }
    if let Some(symbol) = &r.symbol {
        use io::Seek;
        file.rewind()?;
        let mut found = false;
        for line in BufReader::new(file).split(b'\n') {
            if String::from_utf8_lossy(&line?).contains(symbol) {
                found = true;
                break;
            }
        }
        if !found {
            issues.push("symbol missing");
        }
    }
    if let Some(expected) = &r.branch
        && git(&["symbolic-ref", "--short", "HEAD"]).as_ref().ok() != Some(expected)
    {
        issues.push("different branch");
    }
    if let Some(rev) = &r.commit
        && (!valid_oid(rev) || commit(rev).is_err())
    {
        issues.push("commit unavailable");
    }
    Ok(issues)
}

pub fn verify(id: &str, refs: &[Reference]) -> Result<Value> {
    let root = root()?;
    let mut stale = 0;
    let reports = refs
        .iter()
        .map(|r| {
            let issues = check(&root, r)
                .map(|items| json!(items))
                .unwrap_or_else(|e| json!([e.to_string()]));
            let outdated = issues.as_array().is_some_and(|v| !v.is_empty());
            stale += usize::from(outdated);
            json!({"path":r.path,"stale":outdated,"issues":issues})
        })
        .collect::<Vec<_>>();
    Ok(json!({"id":id,"checked":reports.len(),"stale":stale,"references":reports}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn verify_rejects_traversal_and_git_options() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        fs::create_dir(&root)?;
        let outside = dir.path().join("private");
        fs::write(&outside, "never read this")?;
        assert!(open_inside(&root, Path::new("../private")).is_err());
        assert!(open_inside(&root, &outside).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(&outside, root.join("link"))?;
            symlink(dir.path(), root.join("linked_dir"))?;
            assert!(open_inside(&root, Path::new("link")).is_err());
            assert!(open_inside(&root, Path::new("linked_dir/private")).is_err());
        }
        for rev in [
            "--help",
            "-c",
            "--output=file",
            "HEAD:private",
            "HEAD^{tree}",
        ] {
            assert!(commit(rev).is_err());
        }
        fs::write(root.join("src"), "fn check() {}")?;
        let mut reference = Reference {
            path: "src".into(),
            symbol: Some("check".into()),
            hash: Some(digest(&File::open(root.join("src"))?)?),
            ..Default::default()
        };
        assert!(check(&root, &reference)?.is_empty());
        fs::write(root.join("src"), "changed")?;
        reference.commit = Some("--output=anything".into());
        assert_eq!(
            check(&root, &reference)?,
            ["hash mismatch", "symbol missing", "commit unavailable"]
        );
        Ok(())
    }
}
