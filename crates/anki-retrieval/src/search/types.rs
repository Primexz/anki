use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename = "Request", deny_unknown_fields)]
pub struct SearchRequest {
    #[serde(default)]
    pub query: String,
    pub project: Option<String>,
    pub all_projects: Option<bool>,
    pub kind: Option<String>,
    pub tag: Option<String>,
    pub file: Option<String>,
    pub symbol: Option<String>,
    pub branch: Option<String>,
    pub limit: Option<usize>,
    pub budget: Option<usize>,
    pub explain: Option<bool>,
    pub semantic: Option<bool>,
    pub startup: Option<bool>,
    #[serde(default)]
    pub include_references: bool,
}

#[derive(Debug)]
pub struct SearchCandidate {
    pub id: String,
    /// One-based rank after all boosts, before any caller-side filtering.
    pub rank: usize,
    pub signals: RankingSignals,
}

// Keep serialized fields in the same key order as the original JSON maps.
#[derive(Debug, Default, Serialize)]
pub struct RankingSignals {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bm25: Option<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cosine: Option<Signal>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub current_project: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_title: Option<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<Signal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identifier: Option<Signal>,
}

impl RankingSignals {
    pub fn has_direct_match(&self, min_cosine: f64) -> bool {
        self.bm25.is_some()
            || self.identifier.is_some()
            || self.exact_title.is_some()
            || self.cosine.as_ref().is_some_and(|s| s.value >= min_cosine)
    }
}

#[derive(Debug, Serialize)]
pub struct Signal {
    pub rank: usize,
    pub rrf: f64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seeds: Vec<String>,
    pub value: f64,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub budget: SearchBudget,
    pub has_more: bool,
    pub results: Vec<SearchHit>,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct SearchBudget {
    pub estimated: bool,
    pub requested: usize,
    pub used: usize,
}

#[derive(Debug, Serialize)]
pub struct SearchHit {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<Explanation>,
    pub id: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<anki_domain::Reference>,
    pub revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    pub snippet: String,
    pub title: String,
}

#[derive(Debug, Serialize)]
pub struct Explanation {
    #[serde(flatten)]
    pub signals: RankingSignals,
    pub importance: String,
    pub section: i64,
    pub semantic: SemanticStatus,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SemanticStatus {
    Enabled,
    Unavailable,
    Off,
}
