//! Combine bounded hybrid recall with resumable index probes. A probe's
//! page size limits a single read, never the number of related memories.
use crate::{
    Db,
    error::{Result, internal},
};
use anki_domain::Memory;
use anki_retrieval::{SearchRequest, search_candidates};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashMap};

struct Probe {
    sql: &'static str,
    key: String,
    after: String,
    weight: usize,
    wrapped: bool,
}

struct Postings {
    expr: String,
    pivot: i64,
    after: i64,
    end: i64,
}

pub(super) struct Discovery {
    anchor: String,
    project: Option<String>,
    probes: Vec<Probe>,
    fts: Option<Postings>,
    first: HashMap<String, usize>,
}

impl Discovery {
    pub(super) async fn new(
        pool: &SqlitePool,
        root: &Memory,
        space: usize,
        hints: &[String],
    ) -> Result<Self> {
        let mut first = HashMap::new();
        let limit = space.div_ceil(256).max(1);
        // Hybrid search already handles unavailable/overloaded local models.
        // Consume only direct signals. In particular a graph path via a
        // shared note must not link two unrelated project records.
        let request = SearchRequest {
            project: root.project_id.clone(),
            query: root.title.clone(),
            limit: Some(limit),
            kind: root.project_id.is_none().then(|| "preference".to_owned()),
            semantic: Some(true),
            ..SearchRequest::default()
        };
        let hits = search_candidates(pool, request)
            .await
            .map_err(|_| internal())?;
        for hit in hits {
            if hit.signals.has_direct_match(0.65) {
                first.insert(hit.id, 60 / hit.rank + 30);
            }
        }
        for (i, hint) in hints.iter().enumerate() {
            first.insert(hint.clone(), 10000usize.saturating_sub(i).max(1000));
        }

        let mut probes = Vec::new();
        let mut add = |sql, key: &str, weight| {
            probes.push(Probe {
                sql,
                key: key.into(),
                after: root.id.clone(),
                wrapped: false,
                weight,
            })
        };
        add(
            "SELECT id FROM memories INDEXED BY review_fingerprints
             WHERE status='active' AND project_id IS (SELECT project_id FROM memories WHERE id=?1)
             AND content_fingerprint=(SELECT content_fingerprint FROM memories WHERE id=?1)
             AND id>?2 ORDER BY id LIMIT ?3",
            &root.id,
            200,
        );
        add(
            "SELECT id FROM memories INDEXED BY review_titles
             WHERE status='active' AND project_id IS (SELECT project_id FROM memories WHERE id=?1)
             AND review_title=(SELECT nullif(review_title,'') FROM memories WHERE id=?1)
             AND id>?2 ORDER BY id LIMIT ?3",
            &root.id,
            80,
        );
        add(
            "SELECT target FROM relations WHERE source=?1 AND relation='contradicts'
             AND target>?2 ORDER BY target LIMIT ?3",
            &root.id,
            220,
        );
        add(
            "SELECT source FROM relations WHERE target=?1 AND relation='contradicts'
             AND source>?2 ORDER BY source LIMIT ?3",
            &root.id,
            220,
        );
        add(
            "SELECT DISTINCT target FROM relations WHERE source=?1 AND target>?2 ORDER BY target LIMIT ?3",
            &root.id,
            120,
        );
        add(
            "SELECT DISTINCT source FROM relations WHERE target=?1 AND source>?2 ORDER BY source LIMIT ?3",
            &root.id,
            120,
        );
        for tag in &root.tags {
            if tag != "auto-capture" {
                add(
                    "SELECT memory_id FROM memory_tags WHERE tag=?1 AND memory_id>?2 ORDER BY memory_id LIMIT ?3",
                    tag,
                    15,
                );
            }
        }
        for path in root
            .references
            .iter()
            .map(|r| &r.path)
            .collect::<BTreeSet<_>>()
        {
            add(
                "SELECT DISTINCT memory_id FROM memory_references WHERE path=?1 AND memory_id>?2 ORDER BY memory_id LIMIT ?3",
                path,
                40,
            );
        }
        for symbol in root
            .references
            .iter()
            .filter_map(|r| r.symbol.as_ref())
            .collect::<BTreeSet<_>>()
        {
            add(
                "SELECT DISTINCT memory_id FROM memory_references WHERE symbol=?1 AND memory_id>?2 ORDER BY memory_id LIMIT ?3",
                symbol,
                55,
            );
        }

        // Focus on distinctive body terms to find similar text with a
        // different title even when there are no tags or links. Quoted
        // alphanumeric terms are the only user data passed to MATCH.
        let mut words = root
            .content
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| (5..=128).contains(&s.len()))
            .collect::<Vec<_>>();
        words.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut terms = BTreeSet::new();
        for word in words {
            terms.insert(format!("\"{}\"", word.to_lowercase()));
            if terms.len() == 2 {
                break;
            }
        }
        let mut expressions = Vec::new();
        if !terms.is_empty() {
            expressions.push(terms.into_iter().collect::<Vec<_>>().join(" AND "));
        }
        let title = root
            .title
            .split(|c: char| !c.is_alphanumeric())
            .filter(|s| !s.is_empty())
            .take(8)
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(" AND ");
        if !title.is_empty() {
            expressions.push(title);
        }
        // Start just past this memory's last indexed section. A later
        // anchor thus advances through common body terms even if the
        // previous request used its entire window on the first page.
        let fts = if expressions.is_empty() {
            None
        } else {
            let pivot = sqlx::query_scalar(
                "SELECT section_id FROM search_sections WHERE memory_id=?
                 ORDER BY ordinal DESC LIMIT 1",
            )
            .bind(&root.id)
            .fetch_optional(pool)
            .await?
            .unwrap_or(0);
            Some(Postings {
                expr: expressions.join(" OR "),
                pivot,
                after: pivot,
                end: i64::MAX,
            })
        };
        Ok(Self {
            anchor: root.id.clone(),
            project: root.project_id.clone(),
            probes,
            fts,
            first,
        })
    }

    pub(super) async fn next(
        &mut self,
        db: &mut Db,
        space: usize,
    ) -> Result<Option<(Vec<String>, usize)>> {
        if self.first.is_empty() && self.probes.is_empty() && self.fts.is_none() {
            return Ok(None);
        }
        let channels = (self.probes.len() + usize::from(self.fts.is_some())).max(1);
        let count = (space.div_ceil(64).clamp(64, 1024) / channels).clamp(2, 128);
        let mut scores = std::mem::take(&mut self.first);
        let mut reads = scores.len();
        for probe in &mut self.probes {
            // Keyset page around this anchor, wrapping once at the end.
            // LIMIT applies to raw postings before eligibility checks.
            let mut left = count;
            loop {
                let ids: Vec<String> = sqlx::query_scalar(probe.sql)
                    .bind(&probe.key)
                    .bind(&probe.after)
                    .bind(left as i64)
                    .fetch_all(&mut *db)
                    .await?;
                reads += ids.len();
                left -= ids.len();
                let mut done = false;
                for id in ids {
                    if probe.wrapped && id >= self.anchor {
                        done = true;
                        break;
                    }
                    probe.after.clone_from(&id);
                    *scores.entry(id).or_default() += probe.weight;
                }
                if done || (left > 0 && probe.wrapped) {
                    probe.after.clear();
                    break;
                }
                if left == 0 {
                    break;
                }
                probe.after.clear();
                probe.wrapped = true;
            }
        }
        self.probes.retain(|probe| !probe.after.is_empty());
        if let Some(mut fts) = self.fts.take() {
            // A rare scope must not turn a single page into a full MATCH
            // scan. Advance by the last posting even if none are eligible.
            let hits: Vec<(i64, Option<String>)> = sqlx::query_as(
                "WITH page AS MATERIALIZED (
                    SELECT rowid AS sid FROM search_fts WHERE search_fts MATCH ?
                    AND rowid>? AND rowid<=? ORDER BY rowid LIMIT ?)
                 SELECT p.sid, CASE WHEN m.project_id IS ? AND m.revision=s.revision
                    AND m.status='active' AND m.importance!='pinned' THEN s.memory_id END
                 FROM page p CROSS JOIN search_sections s ON s.section_id=p.sid
                 CROSS JOIN memories m ON m.id=s.memory_id ORDER BY p.sid",
            )
            .bind(&fts.expr)
            .bind(fts.after)
            .bind(fts.end)
            .bind(count as i64)
            .bind(&self.project)
            .fetch_all(&mut *db)
            .await?;
            reads += hits.len();
            if hits.len() == count {
                fts.after = hits.last().unwrap().0;
                self.fts = Some(fts);
            } else if fts.pivot > 0 && fts.end == i64::MAX {
                fts.after = 0;
                fts.end = fts.pivot;
                self.fts = Some(fts);
            }
            for id in hits
                .into_iter()
                .filter_map(|(_, id)| id)
                .collect::<BTreeSet<_>>()
            {
                *scores.entry(id).or_default() += 25;
            }
        }
        let mut page: Vec<_> = scores.into_iter().collect();
        page.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        Ok(Some((page.into_iter().map(|(id, _)| id).collect(), reads)))
    }
}
