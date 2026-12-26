//! Shared bounds and defaults for search, hooks and MCP reads.
use std::ops::RangeInclusive;

pub const MAX_TOKEN_BUDGET: usize = 100_000;
pub const MIN_MCP_BUDGET: usize = 128;
pub const MAX_SEARCH_LIMIT: usize = 100;

// Zero disables hook recall. MCP reads need room for the response envelope.
pub const HOOK_BUDGET: RangeInclusive<usize> = 0..=MAX_TOKEN_BUDGET;
pub const MCP_BUDGET: RangeInclusive<usize> = MIN_MCP_BUDGET..=MAX_TOKEN_BUDGET;
pub const SEARCH_LIMIT: RangeInclusive<usize> = 1..=MAX_SEARCH_LIMIT;

pub const DEFAULT_SEARCH_BUDGET: u64 = 500;
pub const DEFAULT_SEARCH_LIMIT: u64 = 5;
pub const DEFAULT_SESSION_BUDGET: usize = 1_000;
pub const DEFAULT_PROMPT_BUDGET: usize = 500;
pub const DEFAULT_MCP_BUDGET: usize = 2_000;
pub const DEFAULT_MCP_MAX_BUDGET: usize = 16_000;
pub const DEFAULT_MCP_LIMIT: usize = 10;

/// Locate the phrase or earliest matching term for excerpt budgeting.
pub fn excerpt_match(passage: &str, query: &str) -> Option<std::ops::Range<usize>> {
    let lower = passage.to_ascii_lowercase();
    let q = query.trim().to_ascii_lowercase();
    let locate = |s: &str| lower.find(s).map(|pos| pos..pos + s.len());
    locate(&q).or_else(|| {
        q.split_whitespace()
            .filter_map(locate)
            .min_by_key(|r| r.start)
    })
}

/// Keep a UTF-8 window around the query or the earliest matching term.
pub fn excerpt<'a>(passage: &'a str, query: &str, bytes: usize) -> &'a str {
    if passage.len() <= bytes {
        return passage;
    }
    let found = excerpt_match(passage, query).unwrap_or_default();
    let before = (bytes / 4).min(bytes.saturating_sub(found.len()));
    let start = passage.ceil_char_boundary(
        found
            .start
            .saturating_sub(before)
            .min(passage.len() - bytes),
    );
    &passage[start..passage.floor_char_boundary((start + bytes).min(passage.len()))]
}

#[test]
fn excerpt_keeps_an_exact_fit_including_a_fallback_term() {
    assert_eq!(excerpt("xxxx timeout suffix", "timeout", 7), "timeout");
    assert_eq!(
        excerpt("文📖 Timeout suffix", "absent timeout", 7),
        "Timeout"
    );
    assert_eq!(excerpt("xxxx 📖文 suffix", "📖文", 7), "📖文");
}
