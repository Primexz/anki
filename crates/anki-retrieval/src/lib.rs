//! Transactional, rebuildable section index. Mutations use the caller's write transaction.
mod search;
pub use anki_embeddings::start_workers;
pub use search::{embeddings, search, search_candidates, search_typed, types::*};

use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use sqlx::{Row, SqliteConnection, SqlitePool};
use std::collections::BTreeSet;

pub async fn init(pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&mut *tx)
        .await?;
    anki_embeddings::init(&mut tx).await?;
    sqlx::raw_sql(include_str!("cache.sql"))
        .execute(&mut *tx)
        .await?;
    populate(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn remove(conn: &mut SqliteConnection, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM search_sections WHERE memory_id=?")
        .bind(id)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn reindex(pool: &SqlitePool) -> Result<()> {
    // A cold FTS5 connection reads its config while preparing the DELETE.
    // Reserve the writer first so a lock upgrade cannot bypass the busy timeout.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM search_sections")
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO search_fts(search_fts) VALUES('rebuild')")
        .execute(&mut *tx)
        .await?;
    populate(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Deserialize)]
struct Memory {
    id: String,
    revision: i64,
    status: String,
    title: String,
    summary: String,
    content: String,
    tags: Vec<String>,
    references: Vec<Value>,
}

// Compare revisions in the two partial indexes. Only the next ID in need of
// repair reaches the outer query, which loads the full canonical memory.
const NEXT_REPAIR: &str = r#"SELECT id,revision,status,title,summary,content,tags,"references"
    FROM memories WHERE id=(
        SELECT m.id FROM memories AS m INDEXED BY search_active_revision
        WHERE m.status='active' AND m.id>? AND NOT EXISTS (
            SELECT 1 FROM search_sections AS s INDEXED BY search_head_revision
            WHERE s.ordinal=0 AND s.memory_id=m.id AND s.revision=m.revision
        ) ORDER BY m.id LIMIT 1
    )"#;

async fn populate(conn: &mut SqliteConnection) -> Result<()> {
    // The active-only comparison cannot see leftover inactive sections.
    sqlx::query(
        "DELETE FROM search_sections WHERE memory_id IN (
        SELECT id FROM memories INDEXED BY memories_status WHERE status IN ('archived','superseded')
    )",
    )
    .execute(&mut *conn)
    .await?;
    let mut last = String::new();
    while let Some(row) = sqlx::query(NEXT_REPAIR)
        .bind(&last)
        .fetch_optional(&mut *conn)
        .await?
    {
        let memory = Memory {
            id: row.try_get("id")?,
            revision: row.try_get("revision")?,
            status: row.try_get("status")?,
            title: row.try_get("title")?,
            summary: row.try_get("summary")?,
            content: row.try_get("content")?,
            tags: serde_json::from_str(row.try_get("tags")?)?,
            references: serde_json::from_str(row.try_get("references")?)?,
        };
        write(conn, &memory).await?;
        last = memory.id;
    }
    Ok(())
}

pub async fn index(conn: &mut SqliteConnection, memory: &Value) -> Result<()> {
    let memory = Memory::deserialize(memory)?;
    let current: Option<i64> =
        sqlx::query_scalar("SELECT revision FROM memories WHERE id=? AND status=?")
            .bind(&memory.id)
            .bind(&memory.status)
            .fetch_optional(&mut *conn)
            .await?;
    ensure!(current == Some(memory.revision), "stale memory revision");
    write(conn, &memory).await
}

async fn write(conn: &mut SqliteConnection, memory: &Memory) -> Result<()> {
    remove(conn, &memory.id).await?;
    if memory.status != "active" {
        return Ok(());
    }
    let tags = memory.tags.join(" ");
    let sources = memory
        .references
        .iter()
        .flat_map(|r| {
            ["path", "symbol", "branch", "commit", "hash"]
                .into_iter()
                .filter_map(|k| r[k].as_str())
        })
        .collect::<Vec<_>>()
        .join(" ");
    let metadata = format!("{} {} {tags} {sources}", memory.title, memory.summary);
    // Keep metadata separate so a title hit doesn't swamp every body section.
    for (ordinal, body) in std::iter::once("")
        .chain(sections(&memory.content))
        .enumerate()
    {
        let meta = ordinal == 0;
        let insert = "INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
            VALUES(?,?,?,?,?,?,?,?) RETURNING section_id";
        let section_id: i64 = sqlx::query_scalar(insert)
            .bind(&memory.id)
            .bind(memory.revision)
            .bind(ordinal as i64)
            .bind(if meta { memory.title.as_str() } else { "" })
            .bind(if meta { memory.summary.as_str() } else { "" })
            .bind(if meta { tags.as_str() } else { "" })
            .bind(if meta { sources.as_str() } else { "" })
            .bind(body)
            .fetch_one(&mut *conn)
            .await?;
        let terms = identifiers(if meta { &metadata } else { body });
        if !terms.is_empty() {
            sqlx::query(
                "INSERT INTO search_identifiers(term,section_id) SELECT value,? FROM json_each(?)",
            )
            .bind(section_id)
            .bind(serde_json::to_string(&terms)?)
            .execute(&mut *conn)
            .await?;
        }
    }
    anki_embeddings::enqueue(conn, &memory.id).await
}

// Split on Markdown headings outside fenced code, then cap very long sections at
// whitespace boundaries where possible. All offsets are UTF-8 byte boundaries.
fn sections(content: &str) -> Vec<&str> {
    let mut sections = Vec::new();
    let mut start = 0;
    for (event, span) in pulldown_cmark::Parser::new(content).into_offset_iter() {
        if matches!(
            event,
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::Heading { .. })
        ) {
            split_long(&content[start..span.start], &mut sections);
            start = span.start;
        }
    }
    split_long(&content[start..], &mut sections);
    sections
}

fn split_long<'a>(mut text: &'a str, out: &mut Vec<&'a str>) {
    const SIZE: usize = 1600;
    while !text.trim_start().is_empty() {
        text = text.trim_start();
        let mut end = text.floor_char_boundary(SIZE);
        if end < text.len() {
            end = text[..end]
                .rfind(char::is_whitespace)
                .filter(|i| *i > SIZE / 2)
                .unwrap_or(end);
        }
        out.push(text[..end].trim_end());
        text = &text[end..];
    }
}

// Preserve case and code punctuation. Keep both the literal form and the form
// without sentence punctuation for identifiers embedded in prose.
fn identifiers(text: &str) -> BTreeSet<&str> {
    text.split_whitespace()
        .chain(text.split(|c: char| c.is_whitespace() || "`'\"()[]{}<>,;=".contains(c)))
        .flat_map(|s| [s, s.trim_end_matches(['.', ':', '?', '!'])])
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 1024
                && s.chars()
                    .any(|c| c.is_alphanumeric() || matches!(c, '+' | '#' | '/' | '_' | '$' | '-'))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn startup_comparison_uses_both_covering_indexes() -> Result<()> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await?;
        sqlx::raw_sql(include_str!("../../../migrations/0001_core.sql"))
            .execute(&pool)
            .await?;
        init(&pool).await?;
        let mut explain = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
        let plan = explain
            .push(NEXT_REPAIR)
            .build()
            .bind("")
            .fetch_all(&pool)
            .await?
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join("\n");
        for name in ["search_active_revision", "search_head_revision"] {
            assert!(
                plan.contains(&format!("USING COVERING INDEX {name}")),
                "{plan}"
            );
        }
        assert!(!plan.contains("TEMP B-TREE"), "{plan}");
        Ok(())
    }
}
