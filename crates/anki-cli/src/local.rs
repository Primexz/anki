use crate::args::Project;
use anki_client_core::Client;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::Path,
};
use tempfile::NamedTempFile;

pub fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn prepare(path: &Path) -> Result<NamedTempFile> {
    ensure!(!exists(path)?, "refusing to overwrite {}", path.display());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(NamedTempFile::new_in(parent)?)
}

pub fn save(mut file: NamedTempFile, path: &Path, bytes: &[u8]) -> Result<()> {
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    Ok(())
}

pub fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    save(prepare(path)?, path, bytes)
}

pub fn private_dir(home: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(home)?;
    ensure!(
        fs::symlink_metadata(home)?.is_dir(),
        "ANKI_HOME must be a directory, not a symlink"
    );
    Ok(())
}

pub async fn project(client: &Client, action: Project) -> Result<Value> {
    let cwd = env::current_dir()?;
    let path = cwd.join(".anki.toml");
    if matches!(action, Project::List) {
        return Ok(json!(client.projects().await?));
    }
    let pending = prepare(&path)?;
    let project = match action {
        Project::Init { name } => {
            let name = name
                .as_deref()
                .or_else(|| cwd.file_name()?.to_str())
                .context("provide a project name")?;
            client.create_project(name).await?
        }
        Project::Use { id } => {
            let mut candidates = client
                .projects()
                .await?
                .projects
                .into_iter()
                .filter(|p| p.id == id || p.name == id);
            let project = candidates.next().context("project not found")?;
            ensure!(candidates.next().is_none(), "ambiguous project, use ID");
            project
        }
        Project::List => unreachable!(),
    };
    let raw = toml::to_string(&json!({"project":{"id":project.id}}))?;
    save(pending, &path, raw.as_bytes()).with_context(|| {
        format!(
            "link existing project {} with the project use command",
            project.id
        )
    })?;
    Ok(json!(project))
}
