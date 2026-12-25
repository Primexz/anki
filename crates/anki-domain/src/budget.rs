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
