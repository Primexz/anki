use crate::args::Token;
use anki_cli::local::{exists, prepare, private_dir, save, write_new};
use anki_client_core::{Client, Profile, segment};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::Path;

fn default_config() -> String {
    use anki_client_core::budget::{
        DEFAULT_MCP_BUDGET, DEFAULT_MCP_LIMIT, DEFAULT_MCP_MAX_BUDGET, DEFAULT_PROMPT_BUDGET,
        DEFAULT_SEARCH_BUDGET, DEFAULT_SEARCH_LIMIT, DEFAULT_SESSION_BUDGET,
    };
    format!(
        r#"[server]
bind = "127.0.0.1:7391"
allowed_hosts = []
# Check GitHub for new releases when the owner opens the web UI.
check_for_updates = true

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
api_key = ""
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

pub async fn init(home: &Path) -> Result<Value> {
    private_dir(home)?;
    let config = home.join("config.toml");
    if !exists(&config)? {
        write_new(&config, default_config().as_bytes())?;
    }
    anki_client_core::Config::load(home)?;
    anki_server::init(home).await?;
    Ok(
        json!({"home":home,"config":config,"owner_token_file":home.join("owner.token"),"next":"anki-full serve"}),
    )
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
            let dir = Profile::Full.home()?;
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
