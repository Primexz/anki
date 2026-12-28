use crate::{
    args::{Fields, Query, Scope},
    git,
};
use anki_client_core::{ApiError, Client, Memory, Results, markdown_section, project_in};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, IsTerminal, Read},
    path::Path,
    time::{Duration, Instant},
};

impl Scope {
    pub fn resolve(self) -> Result<Option<String>> {
        if self.shared || self.project.is_some() {
            return Ok(self.project);
        }
        project_in(&env::current_dir()?)
    }
}

pub fn text(value: Option<String>, stdin: bool, implicit: bool) -> Result<Option<String>> {
    if stdin
        || value.as_deref() == Some("-")
        || (value.is_none() && implicit && !io::stdin().is_terminal())
    {
        let mut data = String::new();
        io::stdin().take(262145).read_to_string(&mut data)?;
        ensure!(data.len() <= 262144, "input exceeds 256 KiB");
        return Ok(Some(data));
    }
    Ok(value)
}

pub fn omit_null(mut input: Value) -> Value {
    input.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    input
}

impl Fields {
    pub fn body(self, create: bool) -> Result<Value> {
        let content = text(self.content.or(self.text), self.stdin, create)?;
        let mut body = omit_null(json!({
            "title":self.title,"content":content,"summary":self.summary,
            "kind":self.kind,"importance":self.importance
        }));
        if create {
            let content = content
                .as_deref()
                .filter(|v| !v.trim().is_empty())
                .context("provide memory text, --content or stdin")?;
            if self.title.is_none() {
                let first = content
                    .trim()
                    .lines()
                    .next()
                    .unwrap()
                    .trim_start_matches('#')
                    .trim();
                body["title"] = json!(first.get(..first.floor_char_boundary(256)).unwrap());
            }
            if self.kind.is_none() {
                body["kind"] = json!("note");
            }
            body["project_id"] = json!(self.scope.resolve()?);
        } else if self.scope.shared || self.scope.project.is_some() {
            body["project_id"] = json!(self.scope.resolve()?);
        }
        if !self.tag.is_empty() || self.clear_tags {
            body["tags"] = json!(self.tag);
        }
        if self.clear_references {
            body["references"] = json!([]);
        }
        if !self.file.is_empty() {
            body["references"] = json!(git::references(
                self.file,
                self.symbol,
                self.branch,
                self.commit
            )?);
        }
        ensure!(body != json!({}), "no memory edits supplied");
        Ok(body)
    }
}

impl Query {
    fn body(self, cwd: Option<&Path>) -> Result<Value> {
        let (project, checkout) = if self.all_projects || self.scope.shared {
            (None, false)
        } else if let Some(id) = self.scope.project {
            // Explicit queries still work when the local binding is unreadable.
            let linked = cwd.and_then(|dir| project_in(dir).ok().flatten());
            let checkout = linked.as_ref() == Some(&id);
            (Some(id), checkout)
        } else {
            let linked = project_in(cwd.context("cannot resolve current directory")?)?;
            let checkout = linked.is_some();
            (linked, checkout)
        };
        Ok(omit_null(json!({
            "query":text(self.query,self.stdin,false)?.unwrap_or_default(),
            "project":project,"all_projects":self.all_projects,
            "include_references":checkout.then_some(true),
            "kind":self.kind,"tag":self.tag,"file":git::query_path(self.file)?,
            "symbol":self.symbol,"branch":git::branch(self.branch)?,
            "limit":self.limit,"budget":self.budget,"semantic":self.semantic,"explain":self.explain
        })))
    }

    pub async fn run(self, client: &Client, path: &str) -> Result<Value> {
        let cwd = env::current_dir().ok();
        let mut body = self.body(cwd.as_deref())?;
        let mut checkout = cwd.filter(|_| body["include_references"] == true);
        let send = async |body: &Value| client.send("POST", path, Some(body), None, None).await;
        let output = match send(&body).await {
            // Older servers reject unknown search fields. Retry only that read.
            Err(error) if checkout.is_some() && rejects_references(&error) => {
                checkout = None;
                body.as_object_mut().unwrap().remove("include_references");
                send(&body).await?
            }
            response => response?,
        };
        search_output(output, checkout.as_deref())
    }
}

fn rejects_references(error: &anyhow::Error) -> bool {
    error.downcast_ref::<ApiError>().is_some_and(|e| {
        e.code == "invalid_request"
            && (matches!(
                e.message.as_str(),
                "Unexpected input field" | "Invalid search request"
            ) || e.message.contains("include_references"))
    })
}

fn search_output(mut output: Results, checkout: Option<&Path>) -> Result<Value> {
    for hit in &mut output.results {
        // Only the local client can attest to the state of this checkout.
        hit.metadata.remove("checkout");
        if checkout.is_none() {
            hit.metadata.remove("references");
        }
    }
    let mut value = serde_json::to_value(output)?;
    if let Some(dir) = checkout {
        anki_client_core::git::annotate(
            dir,
            &mut value,
            Instant::now() + Duration::from_millis(250),
        );
    }
    Ok(value)
}

pub async fn revision(client: &Client, id: &str, expected: Option<u64>) -> Result<u64> {
    match expected {
        Some(rev) => Ok(rev),
        None => Ok(client.get(id).await?.revision),
    }
}

pub fn read(memory: Memory, section: Option<String>) -> Result<Value> {
    let Some(heading) = section else {
        return Ok(json!(memory));
    };
    let content = markdown_section(&memory.content, &heading).context("section not found")?;
    Ok(
        json!({"id":memory.id,"revision":memory.revision,"title":memory.title,"section":heading,"content":content}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Command};
    use clap::Parser;
    use std::fs;

    fn query(dir: &Path, args: &[&str]) -> Result<Value> {
        let cli = Cli::<Command>::try_parse_from(
            ["anki-client"].into_iter().chain(args.iter().copied()),
        )?;
        match cli.command {
            Command::Search(q) | Command::Recall(q) => q.body(Some(dir)),
            _ => unreachable!(),
        }
    }

    #[test]
    fn legacy_search_field_errors_allow_retry() {
        let error = |code: &str, message: &str| {
            ApiError {
                code: code.into(),
                message: message.into(),
            }
            .into()
        };
        for message in [
            "Unexpected input field",
            "Invalid search request",
            "unknown field `include_references`",
        ] {
            assert!(rejects_references(&error("invalid_request", message)));
        }
        assert!(!rejects_references(&error(
            "invalid_request",
            "Invalid budget"
        )));
        assert!(!rejects_references(&error(
            "unauthorized",
            "Unexpected input field"
        )));
    }

    #[test]
    fn only_the_linked_project_requests_references() -> Result<()> {
        let repo = tempfile::tempdir()?;
        let dir = repo.path().join("nested");
        fs::create_dir(&dir)?;
        fs::write(repo.path().join(".anki.toml"), "[project]\nid='here'")?;
        for op in ["search", "recall"] {
            let default = query(&dir, &[op, "term"])?;
            assert_eq!(
                default,
                json!({
                    "query":"term", "project":"here", "all_projects":false,
                    "semantic":false, "explain":false, "include_references":true
                })
            );
            assert_eq!(query(&dir, &[op, "term", "--project", "here"])?, default);
            let other = query(&dir, &[op, "--project", "there"])?;
            assert_eq!(other["project"], "there");
            assert!(other.get("include_references").is_none());
            for flag in ["--shared", "--all-projects"] {
                let body = query(&dir, &[op, flag])?;
                assert!(body.get("include_references").is_none());
                assert!(body.get("project").is_none());
                assert_eq!(body["all_projects"], flag == "--all-projects");
            }
        }
        Ok(())
    }

    #[test]
    fn explicit_scope_survives_missing_or_invalid_binding() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cwd = dir.path();
        let explicit = ["search", "--project", "here"];
        assert!(query(cwd, &["recall"])?.get("include_references").is_none());
        let unlinked = query(cwd, &explicit)?;
        assert!(unlinked.get("include_references").is_none());
        fs::write(cwd.join(".anki.toml"), "invalid")?;
        assert_eq!(query(cwd, &explicit)?, unlinked);
        assert!(query(cwd, &["search"]).is_err());
        Ok(())
    }

    #[test]
    fn checkout_does_not_replace_explicit_filters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join(".anki.toml"), "[project]\nid='here'")?;
        let body = query(
            dir.path(),
            &[
                "recall",
                "term",
                "--file",
                "missing/source.rs",
                "--symbol",
                "retry",
                "--branch",
                "fix/retry",
                "--budget",
                "200",
                "--semantic",
                "--explain",
            ],
        )?;
        assert_eq!(
            body,
            json!({
                "query":"term", "project":"here", "all_projects":false,
                "file":"missing/source.rs", "symbol":"retry", "branch":"fix/retry",
                "budget":200, "semantic":true, "explain":true, "include_references":true
            })
        );
        Ok(())
    }

    #[test]
    fn checkout_is_local_and_references_are_private() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let clean = json!({"results":[{"id":"a","revision":1,"title":"Test","snippet":"text"}],
                           "has_more":true});
        let mut response = clean.clone();
        response["results"][0]["checkout"] = json!("matches");
        assert_eq!(
            search_output(serde_json::from_value(response.clone())?, Some(dir.path()))?,
            clean
        );
        response["results"][0]["references"] = json!([{"path":"file.rs"}]);
        assert_eq!(
            search_output(serde_json::from_value(response.clone())?, None)?,
            clean
        );
        let checked = search_output(serde_json::from_value(response)?, Some(dir.path()))?;
        assert!(checked["results"][0].get("references").is_none());
        assert_eq!(checked["results"][0]["checkout"], "unknown");
        Ok(())
    }
}
