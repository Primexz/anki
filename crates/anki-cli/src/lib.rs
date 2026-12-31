mod args;
mod git;
pub mod local;
mod memory;

use anki_client_core::{ApiError, Client, Config, Profile, project_in, segment};
use anyhow::{Context, Result, ensure};
use args::Cli;
pub use args::{Command, Project};
use clap::{CommandFactory, FromArgMatches, Subcommand};
use memory::{omit_null, revision, text};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::Path,
    process::ExitCode,
};

pub async fn execute<C: Subcommand>(
    profile: Profile,
    run: impl AsyncFnOnce(C) -> Result<Option<Value>>,
) -> ExitCode {
    let cli = match Cli::<C>::command()
        .name(profile.name())
        .try_get_matches()
        .and_then(|mut matches| Cli::<C>::from_arg_matches_mut(&mut matches))
    {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() && env::args_os().any(|arg| arg == "--json") => {
            eprintln!(
                "{}",
                json!({"error":{"code":"usage","message":e.to_string()}})
            );
            return ExitCode::from(2);
        }
        Err(e) => e.exit(),
    };
    match run(cli.command)
        .await
        .and_then(|out| display(out, cli.json))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            if cli.json {
                let code = e
                    .downcast_ref::<ApiError>()
                    .map_or("cli_error", |e| e.code.as_str());
                let message = e
                    .downcast_ref::<ApiError>()
                    .map_or_else(|| format!("{e:#}"), |e| e.message.clone());
                eprintln!("{}", json!({"error":{"code":code,"message":message}}));
            } else {
                eprintln!(
                    "{}: {}",
                    profile.name(),
                    terminal_safe(format!("{e:#}"), io::stderr().is_terminal())
                );
            }
            ExitCode::FAILURE
        }
    }
}

fn display(out: Option<Value>, json: bool) -> Result<()> {
    let Some(value) = out else { return Ok(()) };
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "{}", render(&value, json, stdout.is_terminal())?)?;
    Ok(())
}

fn render(value: &Value, json: bool, terminal: bool) -> Result<String> {
    if json {
        return Ok(serde_json::to_string(value)?);
    }
    let text = if let Some(content) = value["content"].as_str()
        && value["section"].is_string()
    {
        content.to_owned()
    } else {
        serde_json::to_string_pretty(value)?
    };
    Ok(terminal_safe(text, terminal))
}

pub fn terminal_safe(text: String, terminal: bool) -> String {
    if !terminal {
        return text;
    }
    let mut safe = String::with_capacity(text.len());
    for c in text.chars() {
        if (c.is_control() && !matches!(c, '\n' | '\t'))
            || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
        {
            safe.extend(c.escape_default());
        } else {
            safe.push(c);
        }
    }
    safe
}

pub async fn run<C: Subcommand>(profile: Profile, command: Command) -> Result<Option<Value>> {
    run_with_project::<C, _>(profile, command, local::project).await
}

pub async fn run_with_project<C: Subcommand, P: Subcommand>(
    profile: Profile,
    command: Command<P>,
    project: impl AsyncFnOnce(&Client, P) -> Result<Value>,
) -> Result<Option<Value>> {
    use Command::*;
    let output = match command {
        Completions { shell } => {
            clap_complete::generate(
                shell,
                &mut Cli::<C>::command().name(profile.name()),
                profile.name(),
                &mut io::stdout(),
            );
            return Ok(None);
        }
        Mcp => {
            anki_mcp::run(profile.home()?).await?;
            return Ok(None);
        }
        Hooks { args } => {
            anki_hooks::run(profile, args).await?;
            return Ok(None);
        }
        command => {
            let dir = profile.home()?;
            let client = Client::from_home(&dir, profile == Profile::Client)?;
            remote(&client, &dir, command, project).await?
        }
    };
    Ok(Some(output))
}

async fn fetch(client: &Client, path: &str, params: Value) -> Result<Value> {
    let params = serde_urlencoded::to_string(omit_null(params))?;
    if params.is_empty() {
        return client.request("GET", path, None, None).await;
    }
    client
        .request("GET", &format!("{path}?{params}"), None, None)
        .await
}

async fn remote<P: Subcommand>(
    client: &Client,
    dir: &Path,
    command: Command<P>,
    project: impl AsyncFnOnce(&Client, P) -> Result<Value>,
) -> Result<Value> {
    use Command::*;
    match command {
        Project(action) => project(client, action).await,
        Remember {
            fields,
            idempotency_key,
        } => Ok(json!(
            client
                .remember(&fields.body(true)?, idempotency_key)
                .await?
        )),
        Edit { target, fields } => {
            let body = fields.body(false)?;
            let rev = revision(client, &target.id, target.revision).await?;
            Ok(json!(client.edit(&target.id, &body, rev).await?))
        }
        List {
            scope,
            limit,
            cursor,
            status,
            tag,
        } => {
            let params = json!({
              "project":scope.resolve()?, "limit":limit, "cursor":cursor,
              "status":status,"tag":tag
            });
            fetch(client, "/memories", params).await
        }
        Get { id, section } => memory::read(client.get(&id).await?, section),
        Section { id, heading } => memory::read(client.get(&id).await?, Some(heading)),
        Verify { id } => git::verify(&id, &client.get(&id).await?.references),
        Archive(target) => mutate(client, target, "archive", json!({})).await,
        Restore { target, from } => {
            mutate(
                client,
                target,
                "restore",
                omit_null(json!({"revision":from})),
            )
            .await
        }
        Search(q) => q.run(client, "/search").await,
        Recall(q) => q.run(client, "/recall").await,
        History { id, limit, before } => {
            let path = match id {
                Some(id) => format!("/memories/{}/revisions", segment(&id)?),
                None => "/activity".to_owned(),
            };
            fetch(client, &path, json!({"limit":limit,"before":before})).await
        }
        Link(args) => relation(client, "POST", args).await,
        Unlink(args) => relation(client, "DELETE", args).await,
        Neighbors { id, project, limit } => {
            let project = args::Scope {
                project,
                shared: false,
            }
            .resolve()?;
            fetch(
                client,
                "/graph",
                json!({"root":id,"limit":limit,"project":project}),
            )
            .await
        }
        Review {
            project,
            offset,
            limit,
            reason,
        } => {
            let params = json!({
                "project": project, "offset": offset, "limit": limit, "reason": reason
            });
            fetch(client, "/maintenance/review", params).await
        }
        Merge {
            source,
            target,
            source_revision,
            target_revision,
            content,
            stdin,
            apply,
            preview_token,
            idempotency_key,
            ..
        } => {
            let content = text(content, stdin, false)?;
            let (source_revision, target_revision) = if apply {
                (
                    source_revision.context("missing preview source revision")?,
                    target_revision.context("missing preview target revision")?,
                )
            } else {
                (
                    revision(client, &source, source_revision).await?,
                    revision(client, &target, target_revision).await?,
                )
            };
            let body = omit_null(json!({
                "source": source, "target": target, "content": content,
                "preview": !apply, "preview_token": preview_token,
                "source_revision": source_revision, "target_revision": target_revision
            }));
            client
                .send(
                    "POST",
                    "/maintenance/merge",
                    Some(&body),
                    None,
                    idempotency_key,
                )
                .await
        }
        Undo { id } => {
            client
                .request("POST", "/maintenance/undo", Some(json!({"id":id})), None)
                .await
        }
        Status => client.request("GET", "/status", None, None).await,
        Doctor => {
            let config = Config::load(dir)?;
            let project = project_in(&env::current_dir()?)?;
            let server = client.request("GET", "/status", None, None).await?;
            ensure!(server["api_version"] == "1.0", "incompatible API version");
            if let Some(id) = &project {
                ensure!(
                    client
                        .projects()
                        .await?
                        .projects
                        .iter()
                        .any(|p| &p.id == id),
                    "linked project missing on server"
                );
            }
            Ok(json!({
              "ok":true,"home":dir,"project":project,
              "server":server, "budgets":config.budgets(), "agent_configured":Client::from_home(dir, true).is_ok()
            }))
        }
        Mcp | Hooks { .. } | Completions { .. } => unreachable!(),
    }
}

async fn mutate(client: &Client, target: args::Target, action: &str, body: Value) -> Result<Value> {
    let path = format!("/memories/{}/{action}", segment(&target.id)?);
    let rev = revision(client, &target.id, target.revision).await?;
    client.request("POST", &path, Some(body), Some(rev)).await
}

async fn relation(client: &Client, method: &str, relation: args::Relation) -> Result<Value> {
    let mut body = json!({
        "source":relation.source,
        "target":relation.target,
        "relation":relation.relation
    });
    if relation.relation == "supersedes" {
        body["source_revision"] = json!(client.get(&relation.source).await?.revision);
        body["target_revision"] = json!(client.get(&relation.target).await?.revision);
    }
    client.request(method, "/relations", Some(body), None).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn section_controls_are_escaped_only_for_terminal_output() -> Result<()> {
        let text = "# Title\n\tcafé\x1b]52;c;bad\x07\r\u{9b}2J\u{202e}";
        let value = json!({"section":"Title","content":text});
        let safe = render(&value, false, true)?;
        assert_eq!(
            safe,
            "# Title\n\tcafé\\u{1b}]52;c;bad\\u{7}\\r\\u{9b}2J\\u{202e}"
        );
        assert_eq!(render(&value, false, false)?, text);
        for tty in [true, false] {
            assert_eq!(
                serde_json::from_str::<Value>(&render(&value, true, tty)?)?,
                value
            );
        }
        Ok(())
    }
}
