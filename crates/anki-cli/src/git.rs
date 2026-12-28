//! Local-only reference processing. No file contents leave this module.
use anki_client_core::Reference;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

pub use anki_client_core::git::branch;
use anki_client_core::git::{commit, open_inside, root, safe_path};

fn digest(mut file: &File) -> Result<String> {
    let mut sha = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => sha.update(&buffer[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(hex::encode(sha.finalize()))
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

pub fn references(
    files: Vec<PathBuf>,
    symbol: Option<String>,
    branch_name: Option<String>,
    revision: Option<String>,
) -> Result<Vec<Reference>> {
    let root = root()?;
    let branch = branch(branch_name)?;
    let commit = revision.as_deref().map(commit).transpose()?;
    let current = commit
        .as_ref()
        .is_none_or(|rev| self::commit("HEAD").as_ref().ok() == Some(rev))
        && branch.as_ref().is_none_or(|name| {
            self::branch(Some("current".into())).ok().flatten().as_ref() == Some(name)
        });
    files
        .into_iter()
        .map(|file| {
            let file = file
                .canonicalize()
                .with_context(|| format!("cannot resolve {}", file.display()))?;
            let path = relative(&file, &root)?;
            let file = open_inside(&root, Path::new(path))?;
            let hash = current.then(|| digest(&file)).transpose()?;
            Ok(Reference {
                path: path.to_owned(),
                symbol: symbol.clone(),
                branch: branch.clone(),
                commit: commit.clone(),
                hash,
            })
        })
        .collect()
}

pub fn verify(id: &str, refs: &[Reference]) -> Result<Value> {
    Ok(anki_client_core::git::verify(&root()?, id, refs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn file_digest_matches_raw_bytes_across_buffer_boundaries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("source");
        let data: Vec<u8> = (0..=255).cycle().take(16387).collect();
        for bytes in [&data[..0], &data[..8192], &data[..]] {
            fs::write(&path, bytes)?;
            assert_eq!(
                digest(&File::open(&path)?)?,
                hex::encode(Sha256::digest(bytes))
            );
        }
        Ok(())
    }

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
        let verify = |r: &Reference| {
            anki_client_core::git::verify(&root, "fixture", std::slice::from_ref(r))["references"]
                [0]["issues"]
                .clone()
        };
        assert_eq!(verify(&reference), serde_json::json!([]));
        fs::write(root.join("src"), "changed")?;
        reference.commit = Some("--output=anything".into());
        assert_eq!(
            verify(&reference),
            serde_json::json!(["hash mismatch", "symbol missing", "commit unavailable"])
        );
        Ok(())
    }
}
