use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::File,
    io::{self, Read},
    path::{Component, Path},
    time::Instant,
};

// Open one component at a time relative to the already-open directory.
// A symlink swap must not redirect verification to a different file.
pub fn open_inside(root: &Path, path: &Path) -> Result<File> {
    open_checked(root, path, true, true)
}

fn open_checked(root: &Path, path: &Path, manual: bool, tracked: bool) -> Result<File> {
    ensure!(safe_path(path), "unsafe path");
    #[cfg(unix)]
    let file = {
        use rustix::fs::{AtFlags, Mode, OFlags, open, openat, statat};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut fd = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                fd = openat(
                    fd,
                    part.as_os_str(),
                    flags | OFlags::DIRECTORY,
                    Mode::empty(),
                )?;
                if !manual {
                    ensure!(
                        matches!(
                            statat(&fd, ".git", AtFlags::SYMLINK_NOFOLLOW),
                            Err(rustix::io::Errno::NOENT)
                        ),
                        "nested repository"
                    );
                }
            } else {
                // Check for a deletion without opening an untracked replacement.
                if !manual && !tracked {
                    statat(&fd, part.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
                    anyhow::bail!("untracked file");
                }
                fd = openat(fd, part.as_os_str(), flags, Mode::empty())?;
            }
        }
        File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        // Explicit verification does not consult the Git index.
        let _ = tracked;
        open_canonical(root, path, manual)?
    };
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    Ok(file)
}

#[cfg(any(not(unix), test))]
pub(super) fn open_canonical(root: &Path, path: &Path, manual: bool) -> Result<File> {
    ensure!(manual, "automatic checks require no-follow support");
    let root = root.canonicalize()?;
    let resolved = root.join(path).canonicalize()?;
    ensure!(resolved.starts_with(&root), "outside project");
    Ok(File::open(resolved)?)
}

pub fn safe_path(file: &Path) -> bool {
    !file.as_os_str().is_empty()
        && file
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

// Apply this before the index query as well as before opening files.
// A tracked file can still be a credential, including in an older memory.
pub(super) fn sensitive(path: &str) -> bool {
    const PRIVATE_NAMES: &[&str] = &[
        ".git",
        ".gitmodules",
        ".gitconfig",
        ".gitignore",
        ".gitattributes",
        ".git-credentials",
        ".netrc",
        "_netrc",
        ".npmrc",
        ".pypirc",
        ".yarnrc",
        ".yarnrc.yml",
        ".yarnrc.yaml",
        ".authinfo",
        ".ssh",
        ".gnupg",
        ".aws",
        ".azure",
        ".kube",
        ".docker",
        ".config",
        ".anki",
        ".anki-client",
        ".anki.toml",
        ".htpasswd",
        "kubeconfig",
        "config",
        "settings.xml",
        "application_default_credentials.json",
    ];
    const PRIVATE_STEMS: &[&str] = &[
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
        "id_ed25519_sk",
        "id_ecdsa_sk",
        "private-key",
        "private_key",
        "credential",
        "credentials",
        "secret",
        "secrets",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "service-account",
        "service_account",
    ];
    const PRIVATE_EXTENSIONS: &[&str] = &[
        "pem", "key", "p12", "pfx", "ppk", "jks", "keystore", "kdbx", "keytab", "pkcs8", "token",
    ];
    path.split('/').any(|part| {
        let lower = part.trim().to_ascii_lowercase();
        let name = lower.as_str();
        let plain = name.trim_start_matches('.');
        let stem = plain.split('.').next().unwrap_or_default();
        name.starts_with(".env")
            || name.ends_with(".env")
            || name.split('.').any(|part| part == "tfstate")
            || name.starts_with(".git-")
            || PRIVATE_NAMES.contains(&name)
            || PRIVATE_STEMS.contains(&stem)
            || name
                .split('.')
                .skip(1)
                .any(|ext| PRIVATE_EXTENSIONS.contains(&ext))
            || plain.starts_with("client_secret")
            || plain.starts_with("service-account")
            || ["token", "tokens", "key", "private"].contains(&plain)
            || (["config", "auth", "token", "tokens", "key", "private"].contains(&stem)
                && plain.split('.').skip(1).any(|s| {
                    [
                        "json",
                        "yaml",
                        "yml",
                        "toml",
                        "ini",
                        "xml",
                        "conf",
                        "properties",
                        "txt",
                    ]
                    .contains(&s)
                }))
    })
}

pub(super) enum Evidence {
    File {
        hash: String,
        symbols: Option<HashSet<String>>,
    },
    Missing,
    Unknown,
}

pub(super) fn read(
    root: &Path,
    path: &Path,
    tracked: bool,
    manual: bool,
    symbols: &[&str],
    budget: &mut usize,
    deadline: Instant,
) -> Evidence {
    if Instant::now() >= deadline {
        return Evidence::Unknown;
    }
    let mut file = match open_checked(root, path, manual, tracked) {
        Ok(f) => f,
        Err(e) => {
            #[cfg(unix)]
            if e.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) {
                return Evidence::Missing;
            }
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                return Evidence::Missing;
            }
            return Evidence::Unknown;
        }
    };
    let Ok(meta) = file.metadata() else {
        return Evidence::Unknown;
    };
    #[cfg(unix)]
    if !manual && std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Evidence::Unknown;
    }
    let limit = if manual {
        *budget
    } else {
        (*budget).min(1024 * 1024)
    };
    if meta.len() >= limit as u64 {
        return Evidence::Unknown;
    }
    // Stream once per path. Preserve the tail so a symbol crossing a read
    // boundary is still found, without retaining source in the result cache.
    let overlap = symbols
        .iter()
        .map(|s| s.len())
        .max()
        .unwrap_or(0)
        .saturating_sub(1);
    let mut buf = vec![0; 64 * 1024 + overlap];
    let mut found = HashSet::new();
    let mut binary = false;
    let mut sha = Sha256::new();
    let mut remaining = meta.len() as usize;
    let mut tail = 0;
    loop {
        if Instant::now() >= deadline {
            return Evidence::Unknown;
        }
        let end = buf.len().min(tail + remaining + 1);
        let Ok(n) = file.read(&mut buf[tail..end]) else {
            return Evidence::Unknown;
        };
        *budget -= n;
        if n == 0 || n > remaining {
            if n != 0 || remaining != 0 {
                return Evidence::Unknown;
            }
            break;
        }
        remaining -= n;
        sha.update(&buf[tail..tail + n]);
        if !symbols.is_empty() && !binary {
            let bytes = &buf[..tail + n];
            binary = bytes.contains(&0);
            let text = String::from_utf8_lossy(bytes);
            for &symbol in symbols {
                if !found.contains(symbol) && text.contains(symbol) {
                    found.insert(symbol.to_owned());
                }
            }
            let end = tail + n;
            tail = end.min(overlap);
            buf.copy_within(end - tail..end, 0);
        }
    }
    Evidence::File {
        hash: hex::encode(sha.finalize()),
        symbols: (!binary).then_some(found),
    }
}
