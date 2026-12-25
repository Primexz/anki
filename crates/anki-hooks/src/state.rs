//! One private bounded cache. Keys are hashes, never provider session IDs,
//! memory contents, paths or prompts. Retain the most recently touched sessions.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
};
use tempfile::NamedTempFile;

#[derive(Serialize, Deserialize)]
struct Entry {
    session: String,
    seen: Vec<String>,
}

pub fn key(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    format!("{:x}", hash.finalize())
}

pub fn edit<T>(
    home: &Path,
    session: String,
    run: impl FnOnce(&mut Vec<String>) -> Result<T>,
) -> Result<T> {
    let file = home.join("hook-state.json");
    fs::create_dir_all(home)?;
    let mut options = fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(home.join("hook-state.lock"))?;
    lock.try_lock()?;
    let mut sessions: Vec<Entry> = match file.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_file() && meta.len() <= 512 * 1024,
                "unsafe state file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    meta.permissions().mode() & 0o077 == 0,
                    "unsafe state permissions"
                );
            }
            serde_json::from_slice(&fs::read(&file)?)?
        }
        Err(e) if e.kind() == ErrorKind::NotFound => vec![],
        Err(e) => return Err(e.into()),
    };
    let mut seen = sessions
        .iter()
        .position(|v| v.session == session)
        .map(|pos| sessions.remove(pos).seen)
        .unwrap_or_default();
    let result = run(&mut seen)?;
    seen.drain(..seen.len().saturating_sub(64));
    if !seen.is_empty() {
        sessions.push(Entry { session, seen });
    }
    sessions.drain(..sessions.len().saturating_sub(64));
    let mut pending = NamedTempFile::new_in(home)?;
    serde_json::to_writer(&mut pending, &sessions)?;
    pending.flush()?;
    pending.persist(file)?;
    Ok(result)
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn cooling(home: &Path, endpoint: &str) -> bool {
    let path = home.join("hook-cooldown");
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() <= 128)
    {
        return false;
    }
    let Ok(data) = fs::read_to_string(path) else {
        return false;
    };
    let Some((id, time)) = data.split_once(' ') else {
        return false;
    };
    id == key(&[endpoint])
        && time
            .parse::<u64>()
            .is_ok_and(|until| (1..=15).contains(&until.saturating_sub(now())))
}

pub fn unavailable(home: &Path, endpoint: &str) -> Result<()> {
    fs::create_dir_all(home)?;
    let mut pending = NamedTempFile::new_in(home)?;
    write!(pending, "{} {}", key(&[endpoint]), now() + 15)?;
    pending.persist(home.join("hook-cooldown"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_state_has_two_bounds() {
        let home = tempfile::tempdir().unwrap();
        for i in 0..66 {
            edit(home.path(), format!("s{i}"), |seen| {
                seen.extend((0..66).map(|j| format!("r{j}")));
                Ok(())
            })
            .unwrap();
        }
        let sessions: Vec<Entry> =
            serde_json::from_slice(&fs::read(home.path().join("hook-state.json")).unwrap())
                .unwrap();
        assert_eq!(sessions.len(), 64);
        assert_eq!(sessions[0].session, "s2");
        assert_eq!(sessions[0].seen.len(), 64);
        assert_eq!(sessions[0].seen[0], "r2");
    }
}
