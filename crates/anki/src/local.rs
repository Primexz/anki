use crate::args::{Project, Token};
use anki_client::{Client, segment};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::Path,
};
use tempfile::NamedTempFile;

fn default_config() -> String {
    use anki_client::budget::{
        DEFAULT_MCP_BUDGET, DEFAULT_MCP_LIMIT, DEFAULT_MCP_MAX_BUDGET, DEFAULT_PROMPT_BUDGET,
        DEFAULT_SEARCH_BUDGET, DEFAULT_SEARCH_LIMIT, DEFAULT_SESSION_BUDGET,
    };
    format!(
        r#"[server]
bind = "127.0.0.1:7391"
allowed_hosts = []

[client]
url = "http://127.0.0.1:7391"

[search]
default_limit = {DEFAULT_SEARCH_LIMIT}
default_token_budget = {DEFAULT_SEARCH_BUDGET}

[hooks]
session_budget = {DEFAULT_SESSION_BUDGET}
prompt_budget = {DEFAULT_PROMPT_BUDGET}
timeout_ms = 500

[mcp]
default_budget = {DEFAULT_MCP_BUDGET}
max_budget = {DEFAULT_MCP_MAX_BUDGET}
default_limit = {DEFAULT_MCP_LIMIT}

# Background model review is off. Local health and index checks still run.
# Configure a provider and model before enabling external review.
[maintenance]
enabled = false
interval_minutes = 15
daily_hours = 24
weekly_days = 7

[maintenance.llm]
# base_url = "https://api.openai.com/v1"
# model = "your-model"
api_key_env = "ANKI_LLM_API_KEY"
context_window = 128000
max_output_tokens = 8192

[maintenance.limits]
daily_requests = 100
concurrency = 1
request_timeout_seconds = 180

[backup]
enabled = true
interval_hours = 24
retention_days = 30
retention_weeks = 12
"#
    )
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn prepare(path: &Path) -> Result<NamedTempFile> {
    ensure!(!exists(path)?, "refusing to overwrite {}", path.display());
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(NamedTempFile::new_in(parent)?)
}

fn save(mut file: NamedTempFile, path: &Path, bytes: &[u8]) -> Result<()> {
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    Ok(())
}

pub fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    save(prepare(path)?, path, bytes)
}

fn private_dir(home: &Path) -> Result<()> {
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

pub async fn init(home: &Path) -> Result<Value> {
    private_dir(home)?;
    let config = home.join("config.toml");
    if !exists(&config)? {
        write_new(&config, default_config().as_bytes())?;
    }
    anki_client::Config::load(home)?;
    anki_server::init(home).await?;
    Ok(
        json!({"home":home,"config":config,"owner_token_file":home.join("owner.token"),"next":"anki serve"}),
    )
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
            "link existing project {} using anki project use",
            project.id
        )
    })?;
    Ok(json!(project))
}

async fn revoke(client: &Client, id: &str) -> Result<Value> {
    client
        .request(
            "DELETE",
            &format!("/admin/credentials/{}", segment(id)?),
            None,
            None,
        )
        .await
}

pub async fn token(client: &Client, action: Token) -> Result<Value> {
    match action {
        Token::List => {
            client
                .request("GET", "/admin/credentials", None, None)
                .await
        }
        Token::Revoke { id } => revoke(client, &id).await,
        Token::Create { name, save: false } => Ok(json!(client.create_credential(&name).await?)),
        Token::Create { name, save: true } => {
            let dir = anki_client::home()?;
            private_dir(&dir)?;
            let path = dir.join("agent.token");
            let pending = prepare(&path)?;
            let credential = client.create_credential(&name).await?;
            if let Err(e) = save(pending, &path, credential.token.as_bytes()) {
                if revoke(client, &credential.id).await.is_err() {
                    bail!(
                        "failed to save token and roll back credential, revoke {} manually: {e}",
                        credential.id
                    );
                }
                return Err(e);
            }
            Ok(json!({"id":credential.id,"name":credential.name,"path":path}))
        }
    }
}
