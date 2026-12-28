use crate::Mode;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};
use tempfile::Builder;

pub const HELP: &str = "{binary} hooks install <codex|claude|all> [--recall-only | --stop]
  Default: recall and automatic capture.
  Set [automation] mode in config.toml to capture (default) or off.
  --recall-only omits Stop.
  --stop adds a nonblocking reminder to recall without automatic capture.
{binary} hooks uninstall <codex|claude|all>
{binary} hooks status [codex|claude|all]
{binary} hooks doctor [codex|claude|all]
{binary} hooks run <codex|claude> [--capture | --stop]  (provider JSON on stdin)";

const EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "PreCompact", "Stop"];

#[derive(Clone, Copy)]
pub struct Provider(pub &'static str);
impl Provider {
    fn path(self) -> Result<PathBuf> {
        let (var, dir, file) = match self.0 {
            "codex" => ("CODEX_HOME", ".codex", "hooks.json"),
            _ => ("CLAUDE_CONFIG_DIR", ".claude", "settings.json"),
        };
        let base = match env::var_os(var) {
            Some(val) => {
                ensure!(!val.is_empty(), "{var} is empty");
                PathBuf::from(val)
            }
            None => env::home_dir().context("missing home directory")?.join(dir),
        };
        Ok(base.join(file))
    }

    fn handler(self, exe: &str, event: &str, mode: Mode) -> Value {
        let opt = match (event, mode) {
            ("UserPromptSubmit" | "Stop", Mode::Capture) => " --capture",
            ("Stop", _) => " --stop",
            _ => "",
        };
        json!({"type":"command","command":format!("{exe} hooks run {}{opt}",self.0),"timeout":1})
    }
}

// Pin the installed executable so a repository cannot shadow it on PATH.
fn executable() -> Result<String> {
    let exe = env::current_exe()?;
    let path = exe.to_str().context("binary path must be UTF-8")?;
    ensure!(
        !path.chars().any(char::is_control),
        "unsupported binary path"
    );
    #[cfg(unix)]
    return Ok(format!("'{}'", path.replace('\'', "'\"'\"'")));
    #[cfg(not(unix))]
    {
        ensure!(
            !path.contains(['"', '%', '!', '$', '`']),
            "unsupported binary path"
        );
        Ok(format!("\"{path}\""))
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    match path.symlink_metadata() {
        Ok(meta) => ensure!(meta.is_file(), "settings must be a regular file"),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    Ok(Some(fs::read(path)?))
}

// Keep updates atomic. Uninstall edits the current settings instead of restoring
// the backup: the user may have changed unrelated settings in the meantime.
fn save(path: &Path, old: Option<&[u8]>, value: &Value) -> Result<Option<PathBuf>> {
    let dir = path.parent().context("missing settings directory")?;
    fs::create_dir_all(dir)?;
    let mut pending = Builder::new().prefix(".anki-").tempfile_in(dir)?;
    serde_json::to_writer_pretty(&mut pending, value)?;
    pending.write_all(b"\n")?;
    pending.as_file().sync_all()?;
    let backup = if let Some(bytes) = old {
        let mut copy = Builder::new()
            .prefix("anki-")
            .suffix(".bak")
            .tempfile_in(dir)?;
        copy.write_all(bytes)?;
        copy.as_file().sync_all()?;
        ensure!(
            read(path)?.as_deref() == Some(bytes),
            "settings changed during installation"
        );
        let (_, name) = copy.keep()?;
        pending.persist(path)?;
        Some(name)
    } else {
        pending.persist_noclobber(path)?;
        None
    };
    Ok(backup)
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Install,
    Uninstall,
    Inspect,
}

fn configure(
    path: &Path,
    provider: Provider,
    exe: &str,
    action: Operation,
    mode: Mode,
) -> Result<Value> {
    let old = read(path)?;
    let mut settings: Value = serde_json::from_slice(old.as_deref().unwrap_or(b"{}"))?;
    let original = settings.clone();
    let root = settings.as_object_mut().context("expected a JSON object")?;
    let mut installed = Vec::new();
    let mut capture_prompt = false;
    let mut capture_stop = false;
    let mut reminder = false;
    if root.contains_key("hooks") || action == Operation::Install {
        let hooks = root
            .entry("hooks")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .context("expected hooks object")?;
        for event in EVENTS {
            let legacy = provider.handler(exe, event, Mode::Reminder);
            let capture = provider.handler(exe, event, Mode::Capture);
            let handler = if mode == Mode::Capture {
                &capture
            } else {
                &legacy
            };
            let want =
                action == Operation::Install && (event != "Stop" || mode != Mode::RecallOnly);
            if !hooks.contains_key(event) && !want {
                continue;
            }
            let groups = hooks
                .entry(event)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .context("expected hook groups")?;
            let mut found = false;
            let mut record = |candidate: &Value| match event {
                "UserPromptSubmit" => capture_prompt |= candidate == &capture,
                "Stop" => {
                    capture_stop |= candidate == &capture;
                    reminder |= candidate == &legacy;
                }
                _ => {}
            };
            let original_len = groups.len();
            groups.retain_mut(|group| {
                let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                    return true;
                };
                let len = handlers.len();
                handlers.retain_mut(|candidate| {
                    // Only migrate exact handlers pinned to this executable.
                    if candidate != &legacy && candidate != &capture {
                        return true;
                    }
                    if action != Operation::Inspect {
                        if !want || found {
                            return false;
                        }
                        candidate.clone_from(handler);
                    }
                    found = true;
                    record(candidate);
                    true
                });
                !(handlers.len() != len
                    && handlers.is_empty()
                    && group.as_object().is_some_and(|o| o.len() == 1))
            });
            if original_len > 0 && groups.is_empty() && !want {
                hooks.remove(event);
                continue;
            }
            if want && !found {
                groups.push(json!({"hooks":[handler]}));
                record(handler);
            }
            if want || (action == Operation::Inspect && found) {
                installed.push(event);
            }
        }
        if hooks.is_empty() && original["hooks"] != json!({}) {
            root.remove("hooks");
        }
    }
    let changed = settings != original;
    let backup = if changed {
        save(path, old.as_deref(), &settings)?
    } else {
        None
    };
    let disabled = settings["disableAllHooks"] == true;
    Ok(
        json!({"provider":provider.0,"path":path,"installed":EVENTS[..3].iter().all(|e|installed.contains(e)),
        "events":installed,"capture":capture_prompt && capture_stop,"reminder":reminder,
        "disabled":disabled,"changed":changed,"backup":backup}),
    )
}

pub fn command(args: &[String], binary: &str) -> Result<Vec<Value>> {
    let op = match args[0].as_str() {
        "install" => Operation::Install,
        "uninstall" => Operation::Uninstall,
        "status" | "doctor" => Operation::Inspect,
        _ => bail!("{}", HELP.replace("{binary}", binary)),
    };
    let mut target = None;
    let mut mode = Mode::Capture;
    for arg in &args[1..] {
        match arg.as_str() {
            "--stop" if op == Operation::Install && mode == Mode::Capture => mode = Mode::Reminder,
            "--recall-only" if op == Operation::Install && mode == Mode::Capture => {
                mode = Mode::RecallOnly
            }
            "--provider" => continue,
            name if target.is_none() => target = Some(name),
            _ => bail!("{}", HELP.replace("{binary}", binary)),
        }
    }
    let providers: &[Provider] = match target {
        Some("codex") => &[Provider("codex")],
        Some("claude" | "claude-code") => &[Provider("claude")],
        Some("all" | "both") => &[Provider("codex"), Provider("claude")],
        None if op == Operation::Inspect => &[Provider("codex"), Provider("claude")],
        _ => bail!("{}", HELP.replace("{binary}", binary)),
    };
    let exe = executable()?;
    providers
        .iter()
        .map(|provider| {
            let path = provider.path()?;
            configure(&path, *provider, &exe, op, mode).with_context(|| path.display().to_string())
        })
        .collect()
}
