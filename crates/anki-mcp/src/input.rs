use anki_domain::budget::{MAX_SEARCH_LIMIT, MAX_TOKEN_BUDGET, MIN_MCP_BUDGET};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Fact,
    Decision,
    Preference,
    Procedure,
    Lesson,
    Note,
    Constraint,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Importance {
    Normal,
    High,
    Pinned,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub path: String,
    pub symbol: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub hash: Option<String>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// Use "" to look up a file or symbol without filtering by keywords.
    pub query: String,
    /// Defaults to the linked project, or a matching Git project when capture is enabled, plus shared memories.
    pub project: Option<String>,
    pub all_projects: Option<bool>,
    pub kind: Option<Kind>,
    pub tag: Option<String>,
    /// Exact repo-relative path in a saved reference.
    pub file: Option<String>,
    /// Exact symbol in a saved reference.
    pub symbol: Option<String>,
    pub branch: Option<String>,
    /// Request hybrid search by default. Set false for lexical search, also used when the model is unavailable.
    #[schemars(extend("default" = true))]
    pub semantic: Option<bool>,
    pub explain: Option<bool>,
    #[schemars(range(min = 1, max = MAX_SEARCH_LIMIT))]
    pub limit: Option<usize>,
    /// Approximate tokens, capped by the configured MCP maximum.
    #[schemars(range(min = MIN_MCP_BUDGET, max = MAX_TOKEN_BUDGET))]
    pub budget: Option<usize>,
}

// Decode the entire object first so rmcp never echoes a rejected field,
// value or path. The round trip also rejects positional structs, explicit
// nulls and externally tagged unit enums outside the advertised schema.
#[derive(JsonSchema)]
#[schemars(transparent)]
pub struct Automatic<T>(pub T);

impl<'de, T> Deserialize<'de> for Automatic<T>
where
    T: serde::de::DeserializeOwned + Serialize,
{
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let invalid = || serde::de::Error::custom("Invalid automatic memory arguments.");
        let value = serde_json::Value::deserialize(d).map_err(|_| invalid())?;
        let args: T = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
        if serde_json::to_value(&args).map_err(|_| invalid())? != value {
            return Err(invalid());
        }
        Ok(Self(args))
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    /// Use [] with skip_reason only after checking for new, durable information.
    #[schemars(length(max = 4))]
    pub memories: Vec<CaptureMemory>,
    /// Required exactly when memories is empty, including when flagging focus_ids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "SkipReason")]
    pub skip_reason: Option<SkipReason>,
    /// Copy only from this turn's trusted UserPromptSubmit context or Stop reminder. Omit if absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Uuid")]
    pub review_id: Option<Uuid>,
    /// Matching memory IDs for server review. Verify corrections against the checkout first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>", length(max = 8))]
    pub focus_ids: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    NoDurableFacts,
    AlreadyKnown,
    InsufficientEvidence,
    SensitiveContent,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CaptureMemory {
    pub kind: CaptureKind,
    #[schemars(length(min = 1, max = 120))]
    pub title: String,
    #[schemars(length(min = 1, max = 800))]
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>", length(max = 8))]
    pub tags: Option<Vec<String>>,
    /// Up to 4 verified repo-relative paths with optional symbols for project memories. Never guess.
    /// Omit references for a shared preference. Use decision for a project-specific rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Reference>", length(max = 4))]
    pub references: Option<Vec<anki_domain::Reference>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "CaptureImportance")]
    pub importance: Option<CaptureImportance>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CaptureImportance {
    Normal,
    High,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    Fact,
    Decision,
    Preference,
    Procedure,
    Lesson,
    Note,
    Constraint,
    /// Alias for lesson.
    Fix,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Get {
    /// Use the resolved ID returned by the first page when continuing.
    pub id: String,
    /// Page through the summary instead of the full text.
    #[serde(default)]
    pub summary: bool,
    /// Markdown heading, without #. Includes subsections.
    pub section: Option<String>,
    /// Character offset from next_offset.
    pub offset: Option<usize>,
    /// Pin later pages to the first result's revision.
    pub revision: Option<u64>,
    /// Approximate tokens, capped by the configured MCP maximum.
    #[schemars(range(min = MIN_MCP_BUDGET, max = MAX_TOKEN_BUDGET))]
    pub budget: Option<usize>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Remember {
    /// Reuse this UUID only for retries of the identical save.
    #[serde(skip_serializing)]
    pub idempotency_key: Option<Uuid>,
    pub title: String,
    pub content: String,
    pub kind: Kind,
    pub summary: Option<String>,
    /// Defaults to the linked project, or shared if unlinked.
    pub project_id: Option<String>,
    /// Explicitly save outside the linked project.
    pub shared: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub references: Option<Vec<Reference>>,
    pub importance: Option<Importance>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Update {
    #[serde(skip_serializing)]
    pub id: String,
    #[serde(skip_serializing)]
    pub revision: u64,
    pub title: Option<String>,
    pub content: Option<String>,
    pub kind: Option<Kind>,
    pub summary: Option<String>,
    pub tags: Option<Vec<String>>,
    pub references: Option<Vec<Reference>>,
    pub importance: Option<Importance>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    RelatedTo,
    DependsOn,
    References,
    Supersedes,
    Contradicts,
    DerivedFrom,
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum GraphAction {
    #[default]
    Browse,
    Link,
    Unlink,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Graph {
    #[serde(default)]
    pub action: GraphAction,
    pub source: Option<String>,
    pub target: Option<String>,
    pub relation: Option<Relation>,
    pub source_revision: Option<u64>,
    pub target_revision: Option<u64>,
    pub root: Option<String>,
    pub project: Option<String>,
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<usize>,
    /// Approximate tokens, capped by the configured MCP maximum.
    #[schemars(range(min = MIN_MCP_BUDGET, max = MAX_TOKEN_BUDGET))]
    pub budget: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub project: Option<String>,
    pub reason: Option<String>,
    /// Continue with next_offset, keeping project and reason unchanged.
    pub offset: Option<usize>,
    /// Server page size, 1–500. Output may be shortened to fit budget.
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<usize>,
    /// Approximate tokens, capped by the configured MCP maximum.
    #[schemars(range(min = MIN_MCP_BUDGET, max = MAX_TOKEN_BUDGET))]
    pub budget: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Archive,
    Restore,
    Merge,
    Undo,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Manage {
    pub action: Action,
    /// Merge only. Use a fresh UUID for apply. Reuse only on identical retries.
    pub idempotency_key: Option<Uuid>,
    /// Memory ID (target for merge), or the merge receipt ID for undo.
    pub id: String,
    /// Required current memory revision except for undo.
    pub revision: Option<u64>,
    /// Historical revision for restore.
    pub restore_revision: Option<u64>,
    pub source: Option<String>,
    pub source_revision: Option<u64>,
    pub content: Option<String>,
    /// Merge defaults to preview. Set false only after confirmation.
    pub preview: Option<bool>,
    /// Required for apply. Copy exactly from the matching merge preview.
    pub preview_token: Option<String>,
}
