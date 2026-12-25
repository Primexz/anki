use crate::{
    args::{Fields, Query, Scope},
    git,
};
use anki_client::{Client, Memory, markdown_section, project_in};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, IsTerminal, Read},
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
    pub fn body(self) -> Result<Value> {
        let project = if self.all_projects {
            None
        } else {
            self.scope.resolve()?
        };
        Ok(omit_null(json!({
            "query":text(self.query,self.stdin,false)?.unwrap_or_default(),
            "project":project,"all_projects":self.all_projects,
            "kind":self.kind,"tag":self.tag,"file":git::query_path(self.file)?,
            "symbol":self.symbol,"branch":git::branch(self.branch)?,
            "limit":self.limit,"budget":self.budget,"semantic":self.semantic,"explain":self.explain
        })))
    }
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
