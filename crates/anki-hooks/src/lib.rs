//! Native Codex and Claude Code command hooks.
mod event;
mod install;
mod query;
mod review;
mod state;

use anki_client_core::{AutomationMode, Client, Config, Profile, capture};
use anyhow::{Result, ensure};
use event::Event;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    time::Duration,
};
use tokio::time::{Instant, timeout_at};

const DEADLINE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    RecallOnly,
    Reminder,
    Capture,
}

fn input(reader: impl Read) -> Result<Event> {
    const MAX: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    reader.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX as usize, "oversized hook input");
    Ok(serde_json::from_slice(&bytes)?)
}

fn worker(profile: Profile, provider: &str, mode: Mode, start: Instant) -> Result<Option<Value>> {
    let home = profile.home()?;
    let settings = Config::load(&home)?.hooks;
    let deadline = start + event::duration(&settings);
    let event = input(std::io::stdin().lock())?;
    if Instant::now() >= deadline {
        return Ok(None);
    }
    // Keep blocking DNS and filesystem work off the CLI runtime. The parent
    // can exit after the deadline even when a resolver or stdin is stalled.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        timeout_at(
            deadline,
            event::handle(event, &home, provider, mode, settings, deadline),
        )
        .await
    });
    runtime.shutdown_background();
    if Instant::now() >= deadline {
        return Ok(None);
    }
    result?
}

async fn process(
    profile: Profile,
    provider: String,
    mode: Mode,
    start: Instant,
) -> Result<Option<Value>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = tx.send(worker(profile, &provider, mode, start));
    })?;
    rx.await?
}

pub async fn run(profile: Profile, args: Vec<String>) -> Result<()> {
    match args.first().map(String::as_str) {
        Some("run") => {
            let start = Instant::now();
            let Some(provider @ ("codex" | "claude")) = args.get(1).map(String::as_str) else {
                return Ok(());
            };
            let mode = match &args[2..] {
                [] => Mode::RecallOnly,
                [flag] if flag == "--stop" => Mode::Reminder,
                [flag] if flag == "--capture" => Mode::Capture,
                _ => return Ok(()),
            };
            if let Ok(Ok(Some(message))) = timeout_at(
                start + DEADLINE,
                process(profile, provider.to_owned(), mode, start),
            )
            .await
                && start.elapsed() < DEADLINE
            {
                let _ = writeln!(std::io::stdout().lock(), "{message}");
            }
        }
        None | Some("-h" | "--help" | "help") => {
            println!("{}", install::HELP.replace("{binary}", profile.name()))
        }
        Some(action) => {
            let providers = install::command(&args, profile.name())?;
            let mut report = json!({"providers":providers});
            if matches!(action, "status" | "doctor") {
                let mode = capture::mode(&profile.home()?)?;
                report["automation_mode"] = json!(mode);
                report["capture_enabled"] = json!(mode != AutomationMode::Off);
            }
            if action == "doctor" {
                let config = Config::load(&profile.home()?)?;
                report["budgets"] = config.budgets();
                let settings = config.hooks;
                let deadline = event::duration(&settings);
                report["capture_supported"] = json!(false);
                report["background_maintenance"] = json!(false);
                match Client::from_home(&profile.home()?, true) {
                    Ok(client) => {
                        report["loopback"] = json!(client.is_loopback());
                        let result =
                            tokio::time::timeout(deadline, event::capabilities(&client)).await;
                        if let Ok(Ok(supported)) = result {
                            report["agent_connected"] = json!(true);
                            report["capture_supported"] = json!(supported.capture);
                            report["background_maintenance"] =
                                json!(supported.background_maintenance);
                        } else {
                            report["agent_connected"] = json!(false);
                        }
                    }
                    Err(err) => {
                        report["agent_connected"] = json!(false);
                        report["error"] = json!(err.to_string());
                    }
                }
                report["timeout_ms"] = json!(deadline.as_millis());
            }
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
    }
    Ok(())
}
