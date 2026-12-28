//! Bind optional Git evidence to the digest of the original request.
use super::{current, digest, edit, reserve_review, scope};
use anki_domain::{Importance, Reference, validate_capture_metadata};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;
use uuid::Uuid;

// Leave room for all 64 ordinary receipts, including turns, batch digests,
// later hint decisions and the pending marker. Never evict a bound payload.
const EVIDENCE_BUDGET: usize = 2560;

// Each generated field can reuse its first occurrence in this batch.
// An absent field without a flag always leaves the original input alone.
const COMMIT: u8 = 1;
const BRANCH: u8 = 2;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Generated {
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default)]
    reuse: u8,
}

impl Generated {
    pub(super) fn valid(&self) -> bool {
        let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
        self.reuse & !(COMMIT | BRANCH) == 0
            && (self.reuse & COMMIT == 0 || self.commit.is_none())
            && (self.reuse & BRANCH == 0 || self.branch.is_none())
            && self.hash.as_deref().is_none_or(|s| s.len() == 64 && hex(s))
            && self
                .commit
                .as_deref()
                .is_none_or(|s| matches!(s.len(), 40 | 64) && hex(s))
            && self
                .branch
                .as_deref()
                .is_none_or(|s| !s.is_empty() && s.len() <= 256)
    }

    fn added(original: &Reference, next: Reference) -> Self {
        Self {
            hash: next.hash.filter(|_| original.hash.is_none()),
            commit: next.commit.filter(|_| original.commit.is_none()),
            branch: next.branch.filter(|_| original.branch.is_none()),
            reuse: 0,
        }
    }
}

fn compact(fields: &mut [Generated]) {
    let mut commit = None;
    let mut branch = None;
    for field in fields {
        for (value, shared, flag) in [
            (&mut field.commit, &mut commit, COMMIT),
            (&mut field.branch, &mut branch, BRANCH),
        ] {
            if shared.is_none() {
                shared.clone_from(value);
            } else if value == shared {
                *value = None;
                field.reuse |= flag;
            }
        }
    }
}

fn validate(refs: &[Reference]) -> Result<()> {
    for chunk in refs.chunks(4) {
        ensure!(
            validate_capture_metadata(&[], chunk, Importance::Normal).is_ok(),
            "invalid review references"
        );
    }
    Ok(())
}

/// Reserve the original normalized batch before inspecting any files. On
/// replay, reconstruct the same references even after checkout changes.
pub fn enrich_review(
    home: &Path,
    review_id: Uuid,
    cwd: &Path,
    batch: &[u8],
    refs: &mut [Reference],
) -> Result<()> {
    ensure!(refs.len() <= 16, "too many review references");
    validate(refs)?;
    let Some(mut fields) = reserve_review(home, review_id, cwd, batch, true)? else {
        return Ok(());
    };
    if fields.is_empty() {
        let mut next = refs.to_vec();
        crate::git::enrich(cwd, &mut next);
        validate(&next)?;
        let candidate = if next == refs {
            None
        } else {
            let mut fields = refs
                .iter()
                .zip(next)
                .map(|(r, n)| Generated::added(r, n))
                .collect::<Vec<_>>();
            compact(&mut fields);
            Some(fields)
        };
        // Git runs outside the receipt lock. Recheck scope and configuration
        // before binding, and use the winner if another request got here first.
        let expected = scope(cwd)?;
        let hash = digest(&[batch]);
        let bound = edit(home, |reviews, _| {
            let review = current(reviews, review_id)?;
            ensure!(
                review.scope == expected && review.batch.as_ref() == Some(&hash),
                "review changed"
            );
            if !review.git.as_ref().is_some_and(Vec::is_empty) {
                return Ok(review.git.clone());
            }
            review.git = candidate;
            let evidence: Vec<_> = reviews.iter().filter_map(|r| r.git.as_ref()).collect();
            let fits = serde_json::to_vec(&evidence)?.len() <= EVIDENCE_BUDGET;
            let review = current(reviews, review_id)?;
            if !fits {
                review.git = None;
            }
            Ok(review.git.clone())
        })?;
        let Some(bound) = bound else { return Ok(()) };
        fields = bound;
    }
    ensure!(fields.len() == refs.len(), "review reference mismatch");
    let mut next = refs.to_vec();
    let commit = fields.iter().find_map(|f| f.commit.as_ref());
    let branch = fields.iter().find_map(|f| f.branch.as_ref());
    for (r, generated) in next.iter_mut().zip(&fields) {
        for (original, added, shared, flag) in [
            (&mut r.hash, generated.hash.as_ref(), None, 0),
            (&mut r.commit, generated.commit.as_ref(), commit, COMMIT),
            (&mut r.branch, generated.branch.as_ref(), branch, BRANCH),
        ] {
            let added = if generated.reuse & flag != 0 {
                Some(shared.context("missing shared review field")?)
            } else {
                added
            };
            if let Some(value) = added {
                ensure!(original.is_none(), "review reference mismatch");
                *original = Some(value.clone());
            }
        }
    }
    validate(&next)?;
    refs.clone_from_slice(&next);
    Ok(())
}
