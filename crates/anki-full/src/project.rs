use crate::args::Project;
use anki_client_core::{ApiError, Client, segment};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Write};

pub async fn run(client: &Client, action: Project) -> Result<Value> {
    match action {
        Project::Local(action) => anki_cli::local::project(client, action).await,
        Project::Rename { id, new_name } => {
            client.reject_agent_token()?;
            let path = format!("/projects/{}", segment(&id)?);
            let current = client
                .projects()
                .await?
                .projects
                .into_iter()
                .find(|project| project.id == id)
                .ok_or_else(|| ApiError {
                    code: "not_found".into(),
                    message: "Project ID not found".into(),
                })?;
            let body = json!({"name":new_name.trim(), "expected_name":current.name});
            client.request("PATCH", &path, Some(body), None).await
        }
        Project::Delete {
            id,
            preview,
            confirm_name,
            preview_token,
            json,
        } => {
            client.reject_agent_token()?;
            let path = format!("/projects/{}", segment(&id)?);
            let body = if let (Some(name), Some(token)) = (confirm_name, preview_token) {
                // Never replace a reviewed token, even on a retry after a conflict.
                json!({"confirm_name":name, "preview_token":token})
            } else {
                ensure!(
                    preview || (!json && io::stdin().is_terminal() && io::stderr().is_terminal()),
                    "use --preview first, then supply both --confirm-name and --preview-token"
                );
                let data = client
                    .request("GET", &format!("{path}/deletion-preview"), None, None)
                    .await?;
                ensure!(
                    data["id"] == id,
                    "unexpected project ID in deletion preview"
                );
                if preview {
                    return Ok(data);
                }
                confirm(&id, &data)?
            };
            client.request("DELETE", &path, Some(body), None).await
        }
    }
}

fn confirm(id: &str, data: &Value) -> Result<Value> {
    let field = |key: &str| {
        data[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("invalid deletion preview")
    };
    let name = field("name")?;
    let token = field("preview_token")?;
    let count = |key: &str| {
        data["counts"][key]
            .as_u64()
            .context("invalid deletion counts")
    };
    let mut prompt = io::stderr().lock();
    writeln!(
        prompt,
        "Project ID: {id}\nProject name: {}\n\
         Permanently delete this project and all {} memories?\n\
         {} active, {} archived, {} superseded. This is irreversible.",
        anki_cli::terminal_safe(name.to_owned(), true),
        count("total")?,
        count("active")?,
        count("archived")?,
        count("superseded")?,
    )?;
    write!(prompt, "Type the exact project name to confirm: ")?;
    prompt.flush()?;
    let input = io::stdin().lock().lines().next().transpose()?;
    ensure!(
        input.as_deref() == Some(name),
        "project name did not match exactly, deletion cancelled"
    );
    Ok(json!({"confirm_name":name, "preview_token":token}))
}
