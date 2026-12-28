use anki_client_core::{Client, Profile};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
};
use tempfile::NamedTempFile;

#[derive(Subcommand)]
enum Command {
    /// Verify a remote agent token and save this connection.
    Connect {
        /// HTTPS origin, for example https://memory.example.org
        url: String,
        /// Read the token from standard input instead of the terminal.
        #[arg(long)]
        token_stdin: bool,
    },
    #[command(flatten)]
    Shared(Box<anki_cli::Command>),
}

#[tokio::main]
async fn main() -> ExitCode {
    anki_cli::execute(Profile::Client, run).await
}

async fn run(command: Command) -> Result<Option<Value>> {
    match command {
        Command::Shared(command) => anki_cli::run::<Command>(Profile::Client, *command).await,
        Command::Connect { url, token_stdin } => {
            let origin = Client::origin(&url)?;
            let url = origin.as_str().trim_end_matches('/');
            let home = Profile::Client.home()?;
            ensure!(
                !anki_cli::local::exists(&home.join("owner.token"))?,
                "this directory contains an owner token, choose a separate client home"
            );
            let mut input = String::new();
            if token_stdin {
                io::stdin().take(4097).read_to_string(&mut input)?;
            } else {
                input = rpassword::prompt_password("Agent token: ")?;
            }
            let token = input.trim();
            ensure!(
                input.len() <= 4096 && token.starts_with("anki_agent_"),
                "expected an Anki agent token"
            );
            let client = Client::connect(url, token)?;
            let status = client
                .request("GET", "/status", None, None)
                .await
                .map_err(|error| {
                    if error.is::<anki_client_core::ApiError>() {
                        anyhow::anyhow!("server rejected the connection, check the agent token and allowed_hosts")
                    } else {
                        anyhow::anyhow!("could not reach an Anki server, check the URL and TLS connection")
                    }
                })?;
            ensure!(status["api_version"] == "1.0", "incompatible API version");
            ensure!(
                status["actor"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("agent:")),
                "expected an agent account"
            );
            save(&home, url, token)?;
            Ok(Some(json!({"connected":true,"url":url,"home":home})))
        }
    }
}

fn stage(home: &Path, contents: &str) -> Result<NamedTempFile> {
    let mut file = NamedTempFile::new_in(home)?;
    file.write_all(contents.as_bytes())?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn save(home: &Path, url: &str, token: &str) -> Result<()> {
    anki_cli::local::private_dir(home)?;
    #[cfg(unix)]
    let _lock = {
        use std::os::unix::fs::PermissionsExt;
        let dir = fs::File::open(home)?;
        ensure!(
            dir.metadata()?.permissions().mode() & 0o077 == 0,
            "restrict permissions on {} to 0700",
            home.display()
        );
        dir.lock()?;
        dir
    };
    let config = home.join("config.toml");
    let credential = home.join("agent.token");
    // Validate the existing file before editing it. Preserve comments and hook settings.
    anki_client_core::Config::load(home)?;
    let mut doc = if config.try_exists()? {
        fs::read_to_string(&config)?
            .parse::<toml_edit::DocumentMut>()
            .map_err(|_| anyhow::anyhow!("invalid config.toml"))?
    } else {
        toml_edit::DocumentMut::new()
    };
    if !doc.contains_key("client") {
        doc["client"] = toml_edit::Item::Table(toml_edit::Table::new());
    }
    doc["client"]["url"] = toml_edit::value(url);
    let next = stage(home, &doc.to_string())?;
    let key = stage(home, token)?;
    // Move the previous token out of the way first. Even an interrupted
    // reconnect must never send a token to the wrong server.
    let backup = tempfile::tempdir_in(home)?;
    let previous = backup.path().join("agent.token");
    let previous_config = backup.path().join("config.toml");
    if config.try_exists()? {
        fs::copy(&config, &previous_config)?;
    }
    if anki_cli::local::exists(&credential)? {
        ensure!(
            credential.symlink_metadata()?.is_file(),
            "expected a regular agent.token"
        );
        fs::rename(&credential, &previous)?;
    }
    if let Err(e) = next.persist(&config) {
        if previous.exists() {
            fs::rename(previous, credential)?;
        }
        return Err(e.into());
    }
    if let Err(e) = key.persist(&credential) {
        if previous_config.exists() {
            fs::rename(previous_config, config)?;
        } else {
            fs::remove_file(config)?;
        }
        if previous.exists() {
            fs::rename(previous, credential)?;
        }
        return Err(e).context("could not save the agent token");
    }
    Ok(())
}
