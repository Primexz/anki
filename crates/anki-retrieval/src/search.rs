pub(crate) mod types;
mod vectors;

use anki_domain::budget::{
    DEFAULT_SEARCH_BUDGET, DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT, MAX_TOKEN_BUDGET, excerpt,
};
use anyhow::{Result, ensure};
use futures_util::TryStreamExt;
use serde::Deserialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection, SqlitePool, sqlite::SqliteRow};
use std::collections::BTreeMap;
use types::*;
pub use vectors::embeddings;

type Sql = QueryBuilder<Sqlite>;

// All channels share these predicates, applied before candidate limits.
// The normalized lookups also ensure source fields match a single reference.
fn scope(sql: &mut Sql, r: &SearchRequest) {
    sql.push(" AND m.status='active' AND m.revision=s.revision");
    if r.startup == Some(true) {
        sql.push(" AND m.importance IN ('pinned','high')");
    }
    if r.all_projects != Some(true) {
        sql.push(" AND (m.project_id IS NULL");
        if let Some(project) = &r.project {
            sql.push(" OR m.project_id=").push_bind(project);
        }
        sql.push(")");
    }
    if let Some(k) = &r.kind {
        sql.push(" AND m.kind=").push_bind(k);
    }
    if let Some(t) = &r.tag {
        sql.push(" AND m.id IN (SELECT memory_id FROM memory_tags WHERE tag=")
            .push_bind(t.trim().trim_start_matches('#').to_lowercase())
            .push(")");
    }
    if r.has_source() {
        sql.push(" AND m.id IN (SELECT memory_id FROM memory_references WHERE 1");
        if let Some(f) = &r.file {
            sql.push(" AND path=").push_bind(f);
        }
        if let Some(v) = &r.symbol {
            sql.push(" AND symbol=").push_bind(v);
        }
        if let Some(b) = &r.branch {
            sql.push(" AND branch=").push_bind(b);
        }
        sql.push(")");
    }
}
impl SearchRequest {
    fn has_source(&self) -> bool {
        self.file.is_some() || self.symbol.is_some() || self.branch.is_some()
    }
    fn limit(&self) -> usize {
        self.limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT as usize)
            .min(MAX_SEARCH_LIMIT)
    }
    fn pool(&self) -> i64 {
        (self.limit() * 3 + GRAPH_SEEDS + 1).clamp(24, 256) as i64
    }
}
const POSTINGS: i64 = 512;
const SCOPE_PROBE: i64 = 8192;
const GRAPH_SEEDS: usize = 4;
const NEIGHBORS: usize = 8;

struct Candidate {
    id: String,
    section: i64,
    score: f64,
    signals: RankingSignals,
}
type Candidates = BTreeMap<String, Candidate>;

impl Candidate {
    fn get_or_insert(results: &mut Candidates, id: String, section: i64) -> &mut Self {
        results.entry(id.clone()).or_insert_with(|| Self {
            id,
            section,
            score: 0.,
            signals: RankingSignals::default(),
        })
    }

    fn contribute(&mut self, rank: usize, weight: f64, value: f64) -> Signal {
        let rrf = weight / (60. + rank as f64);
        self.score += rrf;
        Signal {
            rank,
            rrf,
            value,
            seeds: Vec::new(),
        }
    }
}

enum Channel {
    ExactTitle,
    Filter,
    Identifier,
    Bm25,
    Graph,
}

fn merge(
    results: &mut Candidates,
    rows: Vec<SqliteRow>,
    channel: Channel,
    weight: f64,
) -> Result<()> {
    for (i, row) in rows.iter().enumerate() {
        let c = Candidate::get_or_insert(results, row.try_get("id")?, row.try_get("section_id")?);
        let mut signal = c.contribute(i + 1, weight, row.try_get("metric")?);
        match channel {
            Channel::ExactTitle => c.signals.exact_title = Some(signal),
            Channel::Filter => c.signals.filter = Some(signal),
            Channel::Identifier => c.signals.identifier = Some(signal),
            Channel::Bm25 => c.signals.bm25 = Some(signal),
            Channel::Graph => {
                signal.seeds = serde_json::from_str(row.try_get("seeds")?)?;
                c.signals.graph = Some(signal);
            }
        }
    }
    Ok(())
}

fn ranked(candidates: &Candidates) -> Vec<&Candidate> {
    let mut ranked = candidates.values().collect::<Vec<_>>();
    ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));
    ranked
}

pub async fn search(pool: &SqlitePool, input: &Value) -> Result<Value> {
    let response = search_typed(pool, SearchRequest::deserialize(input)?).await?;
    Ok(serde_json::to_value(response)?)
}

pub async fn search_typed(pool: &SqlitePool, request: SearchRequest) -> Result<SearchResponse> {
    let RankedSearch {
        mut tx,
        ordered,
        semantic,
    } = rank(pool, &request, Projection::Hits).await?;
    let response = render(&mut tx, &request, ordered, semantic).await?;
    tx.commit().await?;
    Ok(response)
}

/// Return the same ranked prefix without rendering passages. The token budget
/// and explain flag apply only to the public search presentation.
pub async fn search_candidates(
    pool: &SqlitePool,
    request: SearchRequest,
) -> Result<Vec<SearchCandidate>> {
    let RankedSearch { tx, ordered, .. } = rank(pool, &request, Projection::Candidates).await?;
    tx.commit().await?;
    Ok(ordered
        .into_iter()
        .take(request.limit())
        .enumerate()
        .map(|(i, (c, _))| SearchCandidate {
            id: c.id,
            rank: i + 1,
            signals: c.signals,
        })
        .collect())
}

struct RankedSearch {
    tx: sqlx::Transaction<'static, Sqlite>,
    ordered: Vec<(Candidate, SqliteRow)>,
    semantic: SemanticStatus,
}

enum Projection {
    Candidates,
    Hits,
}

async fn rank(
    pool: &SqlitePool,
    r: &SearchRequest,
    projection: Projection,
) -> Result<RankedSearch> {
    ensure!(
        !(r.all_projects == Some(true) && r.project.is_some()),
        "conflicting project scope"
    );
    ensure!(r.query.len() <= 8192, "query too long");
    let permit = if r.semantic == Some(true) {
        vectors::admit()
    } else {
        None
    };
    let vector = if permit.is_some() {
        anki_embeddings::query(pool, &r.query).await
    } else {
        None
    };
    let mut tx = pool.begin().await?;
    let mut results = Candidates::new();
    lexical(&mut tx, r, &mut results).await?;
    let semantic = if let (Some(vector), Some(permit)) = (vector, permit)
        && vectors::bounded(&mut tx, r, &mut results, vector, permit).await
    {
        SemanticStatus::Enabled
    } else if r.semantic == Some(true) {
        SemanticStatus::Unavailable
    } else {
        SemanticStatus::Off
    };
    expand(&mut tx, r, &mut results).await?;
    let ids = ranked(&results)
        .iter()
        .map(|c| c.section)
        .collect::<Vec<_>>();
    // Only rendered hits need passage sizes. Fetch the actual passages after
    // reranking and budget allocation, still in this read transaction.
    let mut headers = Sql::new("SELECT m.id,m.importance,m.project_id");
    if matches!(projection, Projection::Hits) {
        headers.push(",m.title,m.revision,s.ordinal,
            CASE WHEN s.ordinal>0 THEN octet_length(s.body) WHEN m.summary!='' THEN octet_length(m.summary)
                 ELSE octet_length(m.content) END AS passage_bytes,
            CASE WHEN s.ordinal=0 AND m.summary!='' THEN 0 ELSE octet_length(m.content) END AS body_bytes");
    }
    headers
        .push(" FROM json_each(")
        .push_bind(serde_json::to_string(&ids)?)
        .push(
            ") j CROSS JOIN search_sections s ON s.section_id=j.value
               CROSS JOIN memories m ON m.id=s.memory_id ORDER BY j.key",
        );
    let rows = headers.build().fetch_all(&mut *tx).await?;
    let mut ordered = Vec::new();
    for row in rows {
        let id: &str = row.try_get("id")?;
        let Some(mut c) = results.remove(id) else {
            continue;
        };
        let importance: &str = row.try_get("importance")?;
        let factor = match importance {
            "pinned" => 1.08,
            "high" => 1.04,
            _ => 1.,
        };
        c.score *= factor;
        if r.project.is_some() && row.try_get::<Option<String>, _>("project_id")? == r.project {
            c.score *= 1.08;
            c.signals.current_project = true;
        }
        ordered.push((c, row));
    }
    // A stable sort preserves the original score and id order on boosted ties.
    ordered.sort_by(|a, b| b.0.score.total_cmp(&a.0.score));
    Ok(RankedSearch {
        tx,
        ordered,
        semantic,
    })
}

struct Hit {
    item: SearchHit,
    section: i64,
    body_bytes: usize,
    overhead: usize,
    allowance: usize,
    full: usize,
}

// Keep the full snippet allocation: clients may use terms anywhere in it
// to decide relevance. Charge whole lists only against unused tokens, in
// rank order, after rendering. Never return partial branch evidence.
async fn attach_references(
    conn: &mut SqliteConnection,
    project: &str,
    hits: &mut [SearchHit],
    mut remaining: usize,
) -> Result<usize> {
    let spare = remaining;
    let ids = hits.iter().map(|h| &h.id).collect::<Vec<_>>();
    // One indexed batch of at most MAX_SEARCH_LIMIT IDs in the ranking
    // snapshot. Recheck project membership even for graph neighbors.
    let mut rows = sqlx::query(
        r#"SELECT j.key,m."references" FROM json_each(?) j
           CROSS JOIN memories m ON m.id=j.value
           WHERE m.project_id=? AND octet_length(m."references") BETWEEN 3 AND ?
           ORDER BY j.key"#,
    )
    .bind(serde_json::to_string(&ids)?)
    .bind(project)
    .bind((remaining * 3) as i64)
    .fetch(conn);
    while let Some(row) = rows.try_next().await? {
        let raw: &str = row.try_get(1)?;
        if raw.len() > remaining * 3 {
            continue;
        }
        let hit = &mut hits[row.try_get::<i64, _>(0)? as usize];
        let before = (serde_json::to_vec(&hit)?.len() + 2).div_ceil(3);
        hit.references = serde_json::from_str(raw)?;
        let after = (serde_json::to_vec(&hit)?.len() + 2).div_ceil(3);
        if after - before <= remaining {
            remaining -= after - before;
        } else {
            hit.references.clear();
        }
    }
    Ok(spare - remaining)
}

async fn render(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    ordered: Vec<(Candidate, SqliteRow)>,
    semantic: SemanticStatus,
) -> Result<SearchResponse> {
    let requested = r
        .budget
        .unwrap_or(DEFAULT_SEARCH_BUDGET as usize)
        .min(MAX_TOKEN_BUDGET);
    let limit = r.limit();
    let mut used = 0usize;
    let mut truncated = false;
    let mut results = Vec::new();
    let total = ordered.len();
    // Reserve room for several ranked hits before spending spare tokens on
    // longer passages. A short lower-ranked hit returns its unused share.
    let mut remaining = requested;
    let mut selected = Vec::new();
    for (c, row) in ordered {
        if selected.len() >= limit {
            break;
        }
        let bytes = row.try_get::<i64, _>("passage_bytes")? as usize;
        let explanation = if r.explain == Some(true) {
            Some(Explanation {
                signals: c.signals,
                importance: row.try_get("importance")?,
                section: row.try_get("ordinal")?,
                semantic,
            })
        } else {
            None
        };
        let item = SearchHit {
            id: c.id,
            references: Vec::new(),
            revision: row.try_get("revision")?,
            title: row.try_get("title")?,
            snippet: String::new(),
            score: explanation.as_ref().map(|_| c.score),
            explanation,
        };
        let overhead = serde_json::to_vec(&item)?.len() + 2;
        let full = (overhead + bytes).div_ceil(3);
        let reserve = full.min((overhead + 48).div_ceil(3)).min(remaining);
        if reserve * 3 <= overhead {
            continue;
        }
        remaining -= reserve;
        selected.push(Hit {
            item,
            section: c.section,
            body_bytes: row.try_get::<i64, _>("body_bytes")? as usize,
            overhead,
            allowance: reserve,
            full,
        });
    }
    // Allocate the smallest deficits first so a long top hit can use the
    // entire budget when the other passages are short.
    let mut order: Vec<_> = (0..selected.len()).collect();
    order.sort_by_key(|&i| selected[i].full - selected[i].allowance);
    for (n, i) in order.into_iter().enumerate() {
        let share = remaining.div_ceil(selected.len() - n);
        let hit = &mut selected[i];
        let extra = share.min(hit.full - hit.allowance);
        hit.allowance += extra;
        remaining -= extra;
    }
    // A section body is already bounded by the section index. A fallback
    // prefix is limited by this hit's share, never the entire request.
    let prefixes = selected
        .iter()
        .map(|h| (h.section, h.allowance * 3 - h.overhead))
        .collect::<Vec<_>>();
    let passages: Vec<String> = sqlx::query_scalar(
        "SELECT CASE WHEN s.ordinal>0 THEN s.body WHEN m.summary!='' THEN m.summary
                ELSE substr(m.content,1,j.value->>1) END
         FROM json_each(?) j CROSS JOIN search_sections s ON s.section_id=j.value->>0
         CROSS JOIN memories m ON m.id=s.memory_id ORDER BY j.key",
    )
    .bind(serde_json::to_string(&prefixes)?)
    .fetch_all(&mut *conn)
    .await?;
    for (hit, passage) in selected.into_iter().zip(&passages) {
        let Hit {
            mut item,
            overhead,
            allowance,
            body_bytes,
            ..
        } = hit;
        // Escaping can cost more than octet_length. Spend unallocated
        // tokens only on the extra bytes the current hit actually needs.
        let available = (allowance + remaining).saturating_mul(3) - overhead;
        let mut space = available;
        let (snippet, cost) = loop {
            let snippet = excerpt(passage, &r.query, space);
            let cost = serde_json::to_vec(snippet)?.len() - 2;
            if cost <= available {
                break (snippet, cost);
            }
            // Account for escaping without dropping a whole passage of
            // quotes or backslashes on the first retry.
            space = (space - 1).min(space * available / cost);
        };
        if snippet.is_empty() && !passage.is_empty() {
            truncated = true;
            continue;
        }
        truncated |= snippet.len() < passage.len() || snippet.len() < body_bytes;
        let tokens = (overhead + cost).div_ceil(3);
        remaining = remaining + allowance - tokens;
        used += tokens;
        item.snippet = snippet.to_owned();
        results.push(item);
    }
    if r.include_references
        && let Some(project) = &r.project
        && !results.is_empty()
        && used < requested
    {
        used += attach_references(conn, project, &mut results, requested - used).await?;
    }
    let more = results.len() < total;
    Ok(SearchResponse {
        results,
        budget: SearchBudget {
            requested,
            used,
            estimated: true,
        },
        has_more: more,
        truncated: truncated || more,
    })
}

// A rare project or source should never force a lookup in memories for
// every occurrence of a common word. Probe at most SCOPE_PROBE+1 sections
// using the most selective scope index, within the search read snapshot.
// Small scopes become an in-memory membership test. Larger ones retain
// the posting-first plan and its early LIMIT.
async fn small_scope(conn: &mut SqliteConnection, r: &SearchRequest) -> Result<Option<String>> {
    let filtered = r.has_source() || r.tag.is_some();
    let by_project = !filtered && r.startup != Some(true) && r.all_projects != Some(true);
    if !by_project && !filtered && r.kind.is_none() && r.startup != Some(true) {
        return Ok(None);
    }
    let mut sql = Sql::new("SELECT CASE WHEN count(*)<=");
    sql.push_bind(SCOPE_PROBE)
        .push(" THEN json_group_array(section_id) END FROM (");
    let branches = if by_project && r.project.is_some() {
        2
    } else {
        1
    };
    for branch in 0..branches {
        if branch == 1 {
            sql.push(" UNION ALL ");
        }
        sql.push("SELECT s.section_id FROM memories m INDEXED BY ");
        sql.push(if filtered {
            "sqlite_autoindex_memories_1"
        } else if r.startup == Some(true) {
            "search_startup"
        } else if r.kind.is_some() {
            "search_kind"
        } else {
            "memories_scope"
        });
        sql.push(" CROSS JOIN search_sections s ON s.memory_id=m.id WHERE 1");
        if by_project {
            if branch == 0 {
                sql.push(" AND m.project_id IS NULL");
            } else {
                sql.push(" AND m.project_id=").push_bind(&r.project);
            }
        }
        scope(&mut sql, r);
    }
    sql.push(" LIMIT ").push_bind(SCOPE_PROBE + 1).push(")");
    Ok(sql.build_query_scalar().fetch_one(conn).await?)
}

async fn exact_title(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    results: &mut Candidates,
) -> Result<()> {
    let mut sql=Sql::new("SELECT m.id,s.section_id,1.0 AS metric FROM memories m INDEXED BY search_title
        CROSS JOIN search_sections s ON s.memory_id=m.id AND s.ordinal=0 WHERE m.title COLLATE NOCASE=");
    let query = r.query.trim();
    sql.push_bind(query);
    if !query.contains(char::is_whitespace) && query.chars().any(|c| !c.is_alphanumeric()) {
        sql.push(" AND m.title=").push_bind(query);
    }
    scope(&mut sql, r);
    sql.push(" ORDER BY CASE importance WHEN 'pinned' THEN 0 WHEN 'high' THEN 1 ELSE 2 END,m.id DESC LIMIT ").push_bind(r.pool());
    merge(
        results,
        sql.build().fetch_all(conn).await?,
        Channel::ExactTitle,
        4.,
    )
}

fn coordinates(term: &str) -> Option<&str> {
    let (path, location) = term.split_once(':')?;
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (line, column) = location.split_once(':').unwrap_or((location, "0"));
    (number(line) && number(column)).then_some(path)
}

fn cited_path(term: &str) -> Option<&str> {
    let path = coordinates(term)?;
    (path.contains('/') && !path.split('/').any(|p| matches!(p, "" | "." | ".."))).then_some(path)
}

// Restrict the fallback to one plain source filename. The character set also
// keeps both the FTS phrase and the GLOB suffix literal.
fn source_name(term: &str) -> Option<&str> {
    let name = coordinates(term).unwrap_or(term);
    let (stem, ext) = name.rsplit_once('.')?;
    // Avoid treating arbitrary host:port pairs or version strings as files.
    (matches!(
        ext,
        "rs" | "go" | "py" | "ts" | "tsx" | "js" | "jsx" | "java" | "c" | "cpp" | "h"
    ) && stem.bytes().any(|b| b.is_ascii_alphabetic())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    .then_some(name)
}

async fn identifier_hits(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    exact: &[&str],
    allowed: Option<&str>,
) -> Result<Vec<SqliteRow>> {
    let mut sql = Sql::new(
        "WITH hits AS MATERIALIZED (
        SELECT m.id,s.section_id,s.ordinal FROM search_identifiers i
        CROSS JOIN search_sections s ON s.section_id=i.section_id
        CROSS JOIN memories m ON m.id=s.memory_id WHERE i.term IN (SELECT value FROM json_each(",
    );
    sql.push_bind(serde_json::to_string(exact)?).push("))");
    if let Some(ids) = allowed {
        sql.push(" AND i.section_id IN (SELECT value FROM json_each(")
            .push_bind(ids)
            .push("))");
    } else {
        scope(&mut sql, r);
    }
    sql.push(" ORDER BY i.term,i.section_id LIMIT ").push_bind(POSTINGS).push("
        ), counts AS (SELECT id,section_id,ordinal,count(*) AS matches FROM hits GROUP BY section_id),
        best AS (SELECT *,row_number() OVER (PARTITION BY id ORDER BY matches DESC,ordinal) AS n FROM counts)
        SELECT id,section_id,CAST(matches AS REAL) AS metric FROM best WHERE n=1
        ORDER BY matches DESC,ordinal,id LIMIT ").push_bind(r.pool());
    Ok(sql.build().fetch_all(conn).await?)
}

async fn lexical(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    results: &mut Candidates,
) -> Result<()> {
    let query = r.query.trim();
    if query.is_empty() {
        let mut sql = Sql::new("SELECT m.id,s.section_id,1.0 AS metric FROM memories m");
        // On unfiltered recall the ordering index can stop after LIMIT. With
        // selective filters we want primary-key lookups from the IN subquery.
        if r.has_source() || r.tag.is_some() {
            sql.push(" INDEXED BY sqlite_autoindex_memories_1");
        } else if r.startup == Some(true) {
            sql.push(" INDEXED BY search_startup");
        } else {
            sql.push(" INDEXED BY search_recall");
        }
        sql.push(" CROSS JOIN search_sections s ON s.memory_id=m.id AND s.ordinal=0 WHERE 1");
        scope(&mut sql, r);
        sql.push(" ORDER BY CASE importance WHEN 'pinned' THEN 0 WHEN 'high' THEN 1 ELSE 2 END,m.id DESC LIMIT ").push_bind(r.pool());
        return merge(
            results,
            sql.build().fetch_all(conn).await?,
            Channel::Filter,
            1.,
        );
    }

    let allowed = small_scope(conn, r).await?;
    if allowed.as_deref() == Some("[]") {
        return Ok(());
    }
    exact_title(conn, r, results).await?;
    let terms = super::identifiers(query);
    let code = terms
        .iter()
        .filter(|s| {
            s.chars().any(|c| !c.is_alphanumeric()) || s.chars().skip(1).any(char::is_uppercase)
        })
        .take(8)
        .collect::<Vec<_>>();
    let single = !query.contains(char::is_whitespace);
    if single || !code.is_empty() {
        let exact = if single {
            // Look up quoted coordinates literally before removing the suffix.
            let bare = query.trim_matches(['`', '\'', '"']);
            if bare != query && cited_path(bare).is_some() {
                vec![query, bare]
            } else {
                vec![query]
            }
        } else {
            code.iter().map(|s| **s).collect()
        };
        let mut rows = identifier_hits(conn, r, &exact, allowed.as_deref()).await?;
        // Never reinterpret a literal identifier that already matched in scope.
        if rows.is_empty() {
            let paths = exact
                .iter()
                .filter_map(|s| cited_path(s))
                .collect::<Vec<_>>();
            if !paths.is_empty() {
                rows = identifier_hits(conn, r, &paths, allowed.as_deref()).await?;
            }
        }
        // A unique, verified reference is code evidence. Leave ambiguous
        // names to the ordinary topic search and never override a literal.
        if rows.is_empty() && results.is_empty() && !single {
            let mut files = code.iter().filter_map(|s| source_name(s));
            if let (Some(name), None) = (files.next(), files.next()) {
                let hits = fts(conn, r, Fts::Basename(name), allowed.as_deref()).await?;
                if hits.len() == 1 {
                    rows = hits;
                }
            }
        }
        let precise = single && query.chars().any(|c| !c.is_alphanumeric()) && rows.len() == 1;
        merge(
            results,
            rows,
            Channel::Identifier,
            if code.is_empty() { 0.35 } else { 3. },
        )?;
        if precise {
            return Ok(());
        }
    }

    // Only quoted words reach MATCH. Intersect first, then retry with a
    // selective subset for natural-language prompts with unmatched words.
    let words = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .take(32)
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    if words.is_empty() {
        return Ok(());
    }
    let mut rows = fts(conn, r, Fts::Words(&words), allowed.as_deref()).await?;
    if rows.is_empty() && words.len() > 1 {
        let mut rare = Vec::new();
        for word in &words {
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM (SELECT 1 FROM search_identifiers WHERE term=? LIMIT 513)",
            )
            .bind(word)
            .fetch_one(&mut *conn)
            .await?;
            if count > 0 {
                rare.push((count, word));
            }
        }
        rare.sort_by_key(|(count, word)| (*count, std::cmp::Reverse(word.len())));
        let mut retry = rare
            .into_iter()
            .map(|(_, word)| word.clone())
            .take(2)
            .collect::<Vec<_>>();
        if retry.is_empty() {
            retry.extend(words.iter().max_by_key(|s| s.len()).cloned());
        }
        while !retry.is_empty() && rows.is_empty() {
            rows = fts(conn, r, Fts::Words(&retry), allowed.as_deref()).await?;
            retry.pop();
        }
    }
    merge(results, rows, Channel::Bm25, 1.)
}

enum Fts<'a> {
    Words(&'a [String]),
    Basename(&'a str),
}

async fn fts(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    terms: Fts<'_>,
    allowed: Option<&str>,
) -> Result<Vec<SqliteRow>> {
    let expr = match terms {
        Fts::Basename(name) => format!("sources : \"{name}\""),
        Fts::Words(words) => words
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(" AND "),
    };
    let mut sql = Sql::new(
        "WITH hits AS MATERIALIZED (
        SELECT m.id,s.section_id,s.ordinal,bm25(search_fts,10.0,5.0,4.0,6.0,1.0) AS metric
        FROM search_fts CROSS JOIN search_sections s ON s.section_id=search_fts.rowid
        CROSS JOIN memories m ON m.id=s.memory_id WHERE search_fts MATCH ",
    );
    sql.push_bind(expr);
    if let Some(ids) = allowed {
        // Unary plus forces one MATCH cursor. Seeking each row separately
        // would recompute the global BM25 document frequencies per section.
        sql.push(" AND search_fts.rowid BETWEEN (SELECT min(value) FROM json_each(")
            .push_bind(ids)
            .push(")) AND (SELECT max(value) FROM json_each(")
            .push_bind(ids)
            .push(")) AND +search_fts.rowid IN (SELECT value FROM json_each(")
            .push_bind(ids)
            .push("))");
    } else {
        scope(&mut sql, r);
    }
    sql.push(" ORDER BY search_fts.rowid LIMIT ")
        .push_bind(POSTINGS)
        .push(")");
    if let Fts::Basename(name) = terms {
        // Only metadata sections contain sources. Check literal path suffixes
        // by memory ID. At the posting cap a second match may be hidden.
        sql.push(" SELECT id,section_id,1.0 AS metric FROM hits WHERE (SELECT count(*) FROM hits)<")
            .push_bind(POSTINGS)
            .push(" AND EXISTS (SELECT 1 FROM memory_references WHERE memory_id=hits.id AND ('/' || path) GLOB ")
            .push_bind(format!("*/{name}")).push(") LIMIT 2");
    } else {
        sql.push(", best AS (SELECT *,row_number() OVER (PARTITION BY id ORDER BY metric,ordinal) AS n FROM hits)
            SELECT id,section_id,metric FROM best WHERE n=1 ORDER BY metric,id LIMIT ").push_bind(r.pool());
    }
    Ok(sql.build().fetch_all(conn).await?)
}

async fn expand(
    conn: &mut SqliteConnection,
    r: &SearchRequest,
    results: &mut Candidates,
) -> Result<()> {
    if results.is_empty() || r.query.trim().is_empty() || r.startup == Some(true) {
        return Ok(());
    }
    let seeds = ranked(results)
        .into_iter()
        .take(GRAPH_SEEDS)
        .map(|c| &c.id)
        .collect::<Vec<_>>();
    let ids = serde_json::to_string(&seeds)?;
    let mut sql = Sql::new("WITH seeds AS MATERIALIZED (SELECT value AS id FROM json_each(");
    sql.push_bind(ids).push(")), links AS (
        SELECT target AS id,source AS seed FROM relations WHERE source IN (SELECT id FROM seeds)
        UNION ALL SELECT source,target FROM relations WHERE target IN (SELECT id FROM seeds)
    ), hits AS MATERIALIZED (
        SELECT m.id,s.section_id,l.seed FROM links l CROSS JOIN memories m ON m.id=l.id
        CROSS JOIN search_sections s ON s.memory_id=m.id AND s.ordinal=0 WHERE m.id NOT IN (SELECT id FROM seeds)");
    scope(&mut sql, r);
    sql.push(" LIMIT 128) SELECT id,section_id,CAST(count(DISTINCT seed) AS REAL) AS metric,
        json_group_array(DISTINCT seed) AS seeds FROM hits GROUP BY id ORDER BY metric DESC,id LIMIT ").push_bind(NEIGHBORS as i64);
    merge(
        results,
        sql.build().fetch_all(conn).await?,
        Channel::Graph,
        0.15,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use anki_embeddings::{DIM, MODEL, QueryVector};

    #[test]
    fn coordinates_require_a_relative_path_and_numeric_suffix() {
        assert_eq!(cited_path("src/net.rs:42:7"), Some("src/net.rs"));
        assert_eq!(source_name("net_io.rs:42"), Some("net_io.rs"));
        for term in [
            "Cache::read",
            "Cache::42",
            "localhost:8080",
            "example.org:443",
            "https://example.org/src/net.rs:42",
            "v1.2.3:42",
            "../src/net.rs:42",
            "/src/net.rs:42",
            "src/net.rs:42:7:2",
            "src/net.rs:line",
            "src/net.rs:42:",
        ] {
            assert_eq!(cited_path(term), None, "{term}");
            assert_eq!(source_name(term), None, "{term}");
        }
    }

    #[tokio::test]
    async fn mixed_file_citations_keep_scope_and_literal_priority() -> Result<()> {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await?;
        sqlx::raw_sql(include_str!("../../../migrations/0001_core.sql"))
            .execute(&db)
            .await?;
        sqlx::raw_sql(r#"INSERT INTO projects VALUES('p','project','',''),('q','other','','');
            WITH modules(name) AS (VALUES ('ledger'),('billing'),('routing'),('profile'),('assets'),('render')),
            examples(id,path) AS (VALUES ('local','src/net_io.rs'),('other','src/net_io.rs'),
                ('near','src/net-io.rs'),('literal','src/net_io.rs:9'),
                ('decoy','timeout') UNION ALL SELECT name,'src/'||name||'/codec.rs' FROM modules)
            INSERT INTO memories SELECT id,id,CASE WHEN id='near' THEN 'fix timeout in' ELSE '' END,
                CASE WHEN id IN ('literal','decoy') THEN path ELSE 'text' END,
                'note',CASE WHEN id='other' THEN 'q' ELSE 'p' END,'[]',
                CASE WHEN id IN ('literal','decoy') THEN '[]' ELSE json_array(json_object('path',path)) END,
                'normal','active',1,'','','','',0 FROM examples;
            INSERT INTO memory_references(memory_id,ordinal,path,symbol)
                SELECT id,0,json_extract("references",'$[0].path'),'connect' FROM memories
                WHERE "references"!='[]';"#).execute(&db).await?;
        crate::init(&db).await?;
        for path in ["src/net_io.rs", "src/net_io.rs:42", "`src/net_io.rs:42:7`"] {
            let mut input = json!({"query":format!("fix timeout in {path}"),"project":"p",
                "file":"src/net_io.rs","symbol":"connect","explain":true});
            let output = search(&db, &input).await?;
            assert_eq!(output["results"].as_array().unwrap().len(), 1);
            assert_eq!(output["results"][0]["id"], "local");
            assert_eq!(output["results"][0]["explanation"]["identifier"]["rank"], 1);
            input["symbol"] = json!("wrong");
            assert_eq!(search(&db, &input).await?["results"], json!([]));
        }
        for (query, expected) in [
            ("fix timeout in src/net_io.rs:9", "literal"),
            ("\"src/net_io.rs:9\"", "literal"),
            ("`src/net_io.rs:42`", "local"),
            ("'src/net_io.rs:42:7'", "local"),
            ("fix timeout in net_io.rs", "local"),
            ("fix timeout in net_io.rs:42", "local"),
            ("fix timeout in net_io.rs:42:7", "local"),
            ("fix timeout in src/net-io.rs net_io.rs", "near"),
        ] {
            let output = search(&db, &json!({"query":query,"project":"p","explain":true})).await?;
            assert_eq!(output["results"][0]["id"], expected, "{query}");
            assert_eq!(
                output["results"][0]["explanation"]["identifier"],
                json!({"rank":1,"value":1.0,"rrf":3.0/61.0}),
                "{query}"
            );
            if query == "fix timeout in net_io.rs" {
                assert!(output["results"][0]["explanation"].get("bm25").is_none());
                assert_eq!(output["results"][1]["id"], "near");
                assert_eq!(output["results"][1]["explanation"]["bm25"]["rank"], 1);
            }
        }
        for name in [
            "ledger", "billing", "routing", "profile", "assets", "render",
        ] {
            let query = format!("codec.rs {name} regression");
            let output = search(&db, &json!({"query":query,"project":"p","explain":true})).await?;
            assert_eq!(output["results"].as_array().unwrap().len(), 1, "{query}");
            assert_eq!(output["results"][0]["id"], name);
            assert!(
                output["results"][0]["explanation"]
                    .get("identifier")
                    .is_none()
            );
        }

        // Fill the scoped probe with folded lookalikes. Only one literal
        // path is visible within the cap, so uniqueness is inconclusive.
        sqlx::query(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<?)
            INSERT INTO memories SELECT 'fold'||i,'fold','','text','note','p','[]','[]','normal',
            'active',1,'','','','',0 FROM seq",
        )
        .bind(POSTINGS - 2)
        .execute(&db)
        .await?;
        sqlx::query("INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
            SELECT id,1,0,title,'','','src/net-io.rs','' FROM memories WHERE title='fold'")
            .execute(&db).await?;
        let output = search(
            &db,
            &json!({"query":"fix timeout in net_io.rs","project":"p","explain":true}),
        )
        .await?;
        assert_eq!(output["results"][0]["id"], "near");
        assert!(
            output["results"][0]["explanation"]
                .get("identifier")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn cosine_alone_must_reach_the_direct_match_threshold() {
        for (value, expected) in [(0.6499, false), (0.65, true)] {
            let mut candidates = Candidates::new();
            let c = Candidate::get_or_insert(&mut candidates, "id".into(), 1);
            c.signals.cosine = Some(c.contribute(1, 1., value));
            assert_eq!(c.signals.has_direct_match(0.65), expected);
        }
    }

    #[tokio::test]
    async fn vector_scope_revision_version_and_fusion() -> Result<()> {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(":memory:")
            .await?;
        sqlx::raw_sql(include_str!("../../../migrations/0001_core.sql"))
            .execute(&db)
            .await?;
        super::super::init(&db).await?;
        let mut conn = db.acquire().await?;
        sqlx::raw_sql("INSERT INTO projects VALUES('private','private','','');
            UPDATE embedding_config SET enabled=1;
            WITH examples(id) AS (VALUES('match'),('private'),('stale'),('archived'),('oldmodel'),('oldbuild'),('other'))
            INSERT INTO memories SELECT id,id,'','text','note',CASE WHEN id='private' THEN id END,'[]','[]','normal',
                CASE WHEN id='archived' THEN 'archived' ELSE 'active' END,1,'','','','',0 FROM examples;
            INSERT INTO search_sections(memory_id,revision,ordinal,title,summary,tags,sources,body)
                SELECT id,1,0,title,'','','','' FROM memories;").execute(&mut *conn).await?;
        sqlx::query(
            "INSERT INTO embedding_vectors SELECT section_id,
            CASE WHEN memory_id='stale' THEN 0 ELSE 1 END,
            CASE WHEN memory_id='oldmodel' THEN 'old' ELSE ? END,
            CASE WHEN memory_id='oldbuild' THEN 0 ELSE 1 END,
            CASE WHEN memory_id='other' THEN ? ELSE ? END FROM search_sections",
        )
        .bind(MODEL)
        .bind((-1f32).to_le_bytes().repeat(DIM))
        .bind(1f32.to_le_bytes().repeat(DIM))
        .execute(&mut *conn)
        .await?;
        let req = SearchRequest::deserialize(&json!({"query":"match"}))?;
        let mut results = Candidates::new();
        lexical(&mut conn, &req, &mut results).await?;
        let initial = results["match"].score;
        let vector = |generation| QueryVector {
            generation,
            values: vec![2.; DIM],
        };
        assert!(!vectors::baseline(&mut conn, &req, &mut results, vector(2)).await?);
        assert!(vectors::baseline(&mut conn, &req, &mut results, vector(1)).await?);
        assert_eq!(results.len(), 2);
        assert_eq!(results["match"].signals.cosine.as_ref().unwrap().rank, 1);
        assert_eq!(results["other"].signals.cosine.as_ref().unwrap().rank, 2);
        assert_eq!(results["match"].score, initial + 1. / 61.);
        Ok(())
    }
}

#[cfg(test)]
mod vector_bench;
