mod args;
mod local;
mod project;

use anki_client_core::{Client, Profile, segment, server_bind};
use anyhow::{Context, Result};
use args::Command;
use serde_json::{Value, json};
use std::{fs, io, path::Path, process::ExitCode};

#[tokio::main]
async fn main() -> ExitCode {
    anki_cli::execute(Profile::Full, run).await
}

async fn restore(path: &Path) -> Result<Value> {
    let dir = Profile::Full.home()?;
    anki_server::restore(&dir, path).await?;
    Ok(json!({"restored":path,"home":dir}))
}

async fn run(command: Command) -> Result<Option<Value>> {
    use Command::*;
    let output = match command {
        Init => local::init(&Profile::Full.home()?).await?,
        Serve { bind } => {
            let dir = Profile::Full.home()?;
            let address = server_bind(&dir, bind)?;
            anki_server::serve(dir, address).await?;
            return Ok(None);
        }
        Command::Backup(args::Backup::Restore { path }) => restore(&path).await?,
        Shared(command) => {
            return anki_cli::run_with_project::<Command, _>(Profile::Full, *command, project::run)
                .await;
        }
        command => admin(&Client::from_home(&Profile::Full.home()?, false)?, command).await?,
    };
    Ok(Some(output))
}

async fn admin(client: &Client, command: Command) -> Result<Value> {
    use Command::*;
    match command {
        Token(action) => local::token(client, action).await,
        Command::Backup(action) => {
            let body = match action {
                args::Backup::Create => json!({"action":"create"}),
                args::Backup::Verify { path } => json!({"action":"verify","path":path}),
                args::Backup::Restore { .. } => unreachable!(),
            };
            client
                .request("POST", "/admin/backup", Some(body), None)
                .await
        }
        Reindex => {
            client
                .request("POST", "/admin/reindex", Some(json!({})), None)
                .await
        }
        Maintenance { action } => {
            if action == "status" {
                client
                    .request("GET", "/admin/maintenance", None, None)
                    .await
            } else {
                client
                    .request(
                        "POST",
                        &format!("/admin/maintenance/{}", segment(&action)?),
                        Some(json!({})),
                        None,
                    )
                    .await
            }
        }
        Embeddings { action } => {
            if action == "status" {
                client.request("GET", "/admin/embeddings", None, None).await
            } else {
                client
                    .request(
                        "POST",
                        &format!("/admin/embeddings/{}", segment(&action)?),
                        Some(json!({})),
                        None,
                    )
                    .await
            }
        }
        Export { path, output } => {
            let data = client.request("GET", "/admin/export", None, None).await?;
            if let Some(path) = path.or(output).filter(|p| p != Path::new("-")) {
                anki_cli::local::write_new(&path, &serde_json::to_vec(&data)?)?;
                Ok(json!({"path":path}))
            } else {
                Ok(data)
            }
        }
        Import { path } => {
            let data: Value = if path == Path::new("-") {
                serde_json::from_reader(io::stdin().lock())?
            } else {
                serde_json::from_reader(io::BufReader::new(
                    fs::File::open(&path).with_context(|| path.display().to_string())?,
                ))?
            };
            client
                .request("POST", "/admin/import", Some(data), None)
                .await
        }
        Init | Serve { .. } | Shared(_) => unreachable!(),
    }
}
