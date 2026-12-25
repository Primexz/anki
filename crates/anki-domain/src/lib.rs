//! Canonical memory types and pure validation. Sizes are in UTF-8 bytes unless specified.
pub mod budget;
mod capture;
pub use budget::MAX_TOKEN_BUDGET;
pub use capture::{
    check_review_text, validate_capture, validate_capture_metadata, validate_capture_project_name,
};

use jiff::Timestamp;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;
use uuid::Uuid;

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7())
}
pub fn now() -> String {
    format_timestamp(Timestamp::now())
}

fn format_timestamp(timestamp: Timestamp) -> String {
    format!("{timestamp:.6}")
}

macro_rules! vocabulary {
    ($name:ident { $($item:ident => $wire:literal),+ }) => {
        #[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
        pub enum $name { $( #[serde(rename=$wire)] $item ),+ }
        impl $name {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$item => $wire),+ }
            }
        }
    };
}

vocabulary!(Kind {Fact=>"fact", Decision=>"decision", Preference=>"preference", Procedure=>"procedure", Lesson=>"lesson", Note=>"note", Constraint=>"constraint"});
vocabulary!(Importance {Normal=>"normal", High=>"high", Pinned=>"pinned"});
vocabulary!(Status {Active=>"active", Archived=>"archived", Superseded=>"superseded"});
vocabulary!(Relation {RelatedTo=>"related_to", DependsOn=>"depends_on", References=>"references", Supersedes=>"supersedes", Contradicts=>"contradicts", DerivedFrom=>"derived_from"});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Memory {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub content: String,
    pub kind: Kind,
    pub project_id: Option<String>,
    pub tags: Vec<String>,
    pub references: Vec<Reference>,
    pub importance: Importance,
    pub status: Status,
    pub revision: i64,
    pub created_at: String,
    pub updated_at: String,
    pub created_by: String,
    pub updated_by: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    Field(&'static str),
    Secret,
}
type Result<T> = std::result::Result<T, Invalid>;

pub fn check_secrets(text: &str) -> Result<()> {
    static PATTERNS: LazyLock<RegexSet> = LazyLock::new(|| {
        RegexSet::new([
        r"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----",
        r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b",
        r"\b(?:gh[pousr]_|github_pat_|sk-(?:proj-)?|sk_live_|xox[baprs]-|anki_(?:owner|agent|session)_)[a-zA-Z0-9_-]{16,}",
        r"(?i)\bbearer\s+[a-z0-9._~+/-]{12,}",
        r#"(?i)\b(?:password|passwd|(?:[a-z0-9]+[_-])*(?:secret|token|api[_-]?key))["']?\s*[:=]\s*["']?[a-z0-9+/._~!@#%-]{8,}"#,
        r"(?i)\b[a-z][a-z0-9+.-]*://[^/\s:]+:[^/\s@]+@",
    ]).expect("constant patterns")
    });
    if PATTERNS.is_match(text) {
        Err(Invalid::Secret)
    } else {
        Ok(())
    }
}

pub fn label(value: &str, max: usize) -> Result<String> {
    let v = value.trim();
    if v.is_empty() || v.len() > max || v.chars().any(char::is_control) {
        return Err(Invalid::Field("Invalid or oversized text field"));
    }
    check_secrets(v)?;
    Ok(v.to_owned())
}
pub fn tag(value: &str) -> Result<String> {
    let value = value.trim().trim_start_matches('#').to_lowercase();
    label(&value, 64)
}

impl Reference {
    pub fn validate_path(&mut self) -> Result<()> {
        let path = label(&self.path, 1024)?.replace('\\', "/");
        if path
            .split('/')
            .any(|part| matches!(part, "" | "." | "..") || part.contains(':'))
        {
            return Err(Invalid::Field(
                "Reference path must be repository-relative without traversal",
            ));
        }
        self.path = path;
        Ok(())
    }
}

impl Memory {
    pub fn normalize(&mut self) -> Result<Vec<Section>> {
        self.title = label(&self.title, 256)?;
        if self.content.trim().is_empty()
            || self.content.len() > 262_144
            || self.content.contains('\0')
        {
            return Err(Invalid::Field(
                "Content must be nonempty and at most 256 KiB",
            ));
        }
        if self.summary.len() > 2048 || self.summary.contains('\0') {
            return Err(Invalid::Field("Invalid summary (maximum 2048 bytes)"));
        }
        check_secrets(&self.content)?;
        check_secrets(&self.summary)?;
        if self.tags.len() > 64 || self.references.len() > 64 {
            return Err(Invalid::Field(
                "At most 64 tags and 64 references are allowed",
            ));
        }
        for t in &mut self.tags {
            *t = tag(t)?;
        }
        self.tags.sort();
        self.tags.dedup();
        for r in &mut self.references {
            r.validate_path()?;
            for field in [&mut r.symbol, &mut r.branch, &mut r.commit, &mut r.hash]
                .into_iter()
                .flatten()
            {
                *field = label(field, 256)?;
            }
        }
        sections(&self.content)
    }
}

/// Return the first matching heading and its subsections as original Markdown.
/// Unlike the adjacent ranges used for indexing, this stops at a peer or ancestor.
pub fn markdown_section<'a>(content: &'a str, heading: &str) -> Option<&'a str> {
    let heading = heading.trim();
    let mut matched = None;
    let mut current = None;
    for (event, span) in Parser::new(content).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if let Some((start, parent)) = matched
                    && level <= parent
                {
                    return Some(&content[start..span.start]);
                }
                current = Some((span.start, level, String::new()));
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, _, name)) = &mut current {
                    name.push_str(&text)
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((start, level, name)) = current.take()
                    && matched.is_none()
                    && name.eq_ignore_ascii_case(heading)
                {
                    matched = Some((start, level));
                }
            }
            _ => {}
        }
    }
    matched.map(|(start, _)| &content[start..])
}

/// Adjacent ranges partition the original Markdown without modifying code blocks.
#[derive(Debug, Serialize)]
pub struct Section {
    pub heading: String,
    pub level: i64,
    pub start: i64,
    pub end: i64,
}
fn sections(content: &str) -> Result<Vec<Section>> {
    let mut result = vec![Section {
        heading: String::new(),
        level: 0,
        start: 0,
        end: content.len() as i64,
    }];
    let mut in_heading = false;
    for (event, span) in Parser::new(content).into_offset_iter() {
        let current = result.last_mut().unwrap();
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if span.start == 0 {
                    result.clear()
                } else {
                    current.end = span.start as i64;
                }
                if result.len() >= 1024 {
                    return Err(Invalid::Field("Too many Markdown sections"));
                }
                result.push(Section {
                    heading: String::new(),
                    level: level as i64,
                    start: span.start as i64,
                    end: content.len() as i64,
                });
                in_heading = true;
            }
            Event::End(TagEnd::Heading(_)) => in_heading = false,
            Event::Code(t) | Event::Text(t) if in_heading => current.heading.push_str(&t),
            _ => {}
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_use_fixed_width_utc_microseconds() {
        assert_eq!(
            format_timestamp(Timestamp::UNIX_EPOCH),
            "1970-01-01T00:00:00.000000Z"
        );
        assert_eq!(
            format_timestamp("2026-01-02T03:04:05.123456789+01:00".parse().unwrap()),
            "2026-01-02T02:04:05.123456Z"
        );
    }

    #[test]
    fn section_reads_keep_nested_markdown_and_stop_at_the_first_peer() {
        let body = "## **Run** `CLI`\n前文\n```\n# Hidden\n```\n### Next\nBody\n";
        let text = format!("intro\n{body}## Run CLI\nOther\n");
        assert_eq!(markdown_section(&text, "  ruN cLi\t"), Some(body));
        assert_eq!(markdown_section(&text, "Next"), Some("### Next\nBody\n"));
        assert_eq!(markdown_section(&text, "Hidden"), None);
    }

    #[test]
    fn section_reads_require_a_real_heading_and_fold_ascii_only() {
        let text = "preamble\n\n##\nEmpty\n\nÉté\n---\nLast";
        assert_eq!(markdown_section("preamble", ""), None);
        assert_eq!(markdown_section(text, "  "), Some("##\nEmpty\n\n"));
        assert_eq!(markdown_section(text, "ÉTé"), Some("Été\n---\nLast"));
        assert_eq!(markdown_section(text, "été"), None);
    }

    #[test]
    fn markdown_offsets_are_lossless() {
        let markdown = "前文\n# First **title**\n```\n# not a heading\n```\n\nSub\n---\n";
        let result = sections(markdown).unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[1].heading, "First title");
        assert_eq!(result[2].level, 2);
        assert_eq!(
            result
                .iter()
                .map(|s| &markdown[s.start as usize..s.end as usize])
                .collect::<String>(),
            markdown
        );
    }
    #[test]
    fn only_repository_paths() {
        let mut r = Reference {
            path: String::new(),
            symbol: None,
            commit: None,
            branch: None,
            hash: None,
        };
        for path in [
            "../secret",
            "a/../b",
            "/etc/config",
            "C:/code",
            "c:file",
            r"a\..\b",
            r"\\host\dir",
            r"\root",
            "file:///a",
            "",
        ] {
            r.path = path.into();
            assert!(r.validate_path().is_err(), "{path}");
        }
        r.path = r"src\lib.rs".into();
        r.validate_path().unwrap();
        assert_eq!(r.path, "src/lib.rs");
    }
    #[test]
    fn normalize_and_detect() {
        assert_eq!(tag(" #RuSt ").unwrap(), "rust");
        assert!(tag(" # ").is_err());
        assert_eq!(
            check_secrets("-----BEGIN OPENSSH PRIVATE KEY-----"),
            Err(Invalid::Secret)
        );
        assert_eq!(
            check_secrets("api_key = 'abcdefghijklm'"),
            Err(Invalid::Secret)
        );
        assert!(check_secrets("Pass the token via an environment variable").is_ok());
    }
}
