use crate::{
    App, Config,
    error::{Error, Result},
    sync_dir,
};
use anki_domain::budget;
use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    fs,
    io::{ErrorKind, Write},
    ops::RangeInclusive,
    path::Path,
    sync::atomic::Ordering,
};
use utoipa::ToSchema;

const FILE: &str = "server-settings.json";
type Overrides = Map<String, Value>;

#[derive(Deserialize)]
#[serde(default)]
pub struct Search {
    default_token_budget: u64,
    default_limit: u64,
}
impl Default for Search {
    fn default() -> Self {
        Self {
            default_token_budget: budget::DEFAULT_SEARCH_BUDGET,
            default_limit: budget::DEFAULT_SEARCH_LIMIT,
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub backup_enabled: bool,
    #[schema(minimum = 1, maximum = 87600)]
    pub interval_hours: u64,
    #[schema(minimum = 1, maximum = 36500)]
    pub retention_days: u64,
    #[schema(minimum = 0, maximum = 5200)]
    pub retention_weeks: u64,
    #[schema(minimum = 1, maximum = 100000)]
    pub default_token_budget: u64,
    #[schema(minimum = 1, maximum = 100)]
    pub default_limit: u64,
}

fn read(home: &Path) -> anyhow::Result<Overrides> {
    let path = home.join(FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) => ensure!(meta.is_file() && meta.len() <= 4096, "invalid {FILE}"),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e.into()),
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn resolve(config: &Config, overrides: Overrides) -> anyhow::Result<Settings> {
    let mut fields = json!({
        "backup_enabled":config.backup.enabled,
        "interval_hours":config.backup.interval_hours,
        "retention_days":config.backup.retention_days,
        "retention_weeks":config.backup.retention_weeks,
        "default_token_budget":config.search.default_token_budget,
        "default_limit":config.search.default_limit,
    });
    fields.as_object_mut().unwrap().extend(overrides);
    let s: Settings = serde_json::from_value(fields).context("invalid setting name or type")?;
    ensure!(
        (1..=87600).contains(&s.interval_hours),
        "interval_hours must be 1–87600"
    );
    ensure!(
        (1..=36500).contains(&s.retention_days),
        "retention_days must be 1–36500"
    );
    ensure!(s.retention_weeks <= 5200, "retention_weeks must be 0–5200");
    ensure!(
        (1..=budget::MAX_TOKEN_BUDGET as u64).contains(&s.default_token_budget),
        "default_token_budget must be 1–100000"
    );
    ensure!(
        (1..=budget::MAX_SEARCH_LIMIT as u64).contains(&s.default_limit),
        "default_limit must be 1–100"
    );
    Ok(s)
}
pub fn load(home: &Path, config: &Config) -> anyhow::Result<Settings> {
    resolve(config, read(home)?)
}

pub async fn update(app: &App, input: Value) -> Result<Value> {
    let Value::Object(patch) = input else {
        return Err(Error::invalid("Expected settings object"));
    };
    if patch.is_empty() {
        return Err(Error::invalid("Provide at least one setting"));
    }
    // Order read/merge/persist with other updates and automatic pruning.
    // Nothing waits on I/O between the atomic rename and publication.
    let _guard = app.backup_lock.lock().await;
    let mut overrides = read(&app.home).map_err(Error::internal)?;
    overrides.extend(patch);
    let settings =
        resolve(&app.config, overrides.clone()).map_err(|e| Error::invalid(&e.to_string()))?;
    let mut file = tempfile::NamedTempFile::new_in(&app.home).map_err(Error::internal)?;
    serde_json::to_writer(&mut file, &overrides).map_err(Error::internal)?;
    file.flush().map_err(Error::internal)?;
    file.as_file().sync_all().map_err(Error::internal)?;
    file.persist(app.home.join(FILE)).map_err(Error::internal)?;
    app.settings.send_replace(settings);
    sync_dir(&app.home).map_err(Error::internal)?;
    Ok(json!(settings))
}

#[derive(Serialize, ToSchema)]
struct ClientBudgets {
    session_budget: Option<u64>,
    prompt_budget: Option<u64>,
    default_budget: Option<u64>,
    max_budget: Option<u64>,
    default_limit: Option<u64>,
}

// Read only explicit client values. Missing or invalid settings must not
// prevent an owner from inspecting server health or expose other TOML fields.
async fn client_budgets(home: &Path) -> Option<ClientBudgets> {
    let path = home.join("config.toml");
    let meta = tokio::fs::symlink_metadata(&path).await.ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    let config: toml::Table = toml::from_str(&raw).ok()?;
    let number = |section: &str, key: &str, range: RangeInclusive<usize>| {
        let value = config.get(section)?.get(key)?.as_integer()?;
        let value = usize::try_from(value).ok()?;
        range.contains(&value).then_some(value as u64)
    };
    Some(ClientBudgets {
        session_budget: number("hooks", "session_budget", budget::HOOK_BUDGET),
        prompt_budget: number("hooks", "prompt_budget", budget::HOOK_BUDGET),
        default_budget: number("mcp", "default_budget", budget::MCP_BUDGET),
        max_budget: number("mcp", "max_budget", budget::MCP_BUDGET),
        default_limit: number("mcp", "default_limit", budget::SEARCH_LIMIT),
    })
}

#[derive(Serialize, ToSchema)]
pub struct Overview {
    active: i64,
    archived: i64,
    superseded: i64,
    sections: i64,
    /// Estimated tokens returned by successful recall requests since startup.
    recall_tokens: u64,
    /// Successful search and recall requests since startup.
    search_count: u64,
    empty_searches: u64,
    /// All recorded mutation events in the vault, across restarts.
    mutations: i64,
    pending_jobs: i64,
    /// Unix seconds, or zero when no successful snapshot is known.
    backup_last_success: u64,
    database_bytes: u64,
    wal_bytes: u64,
    /// Explicit values from the server home's config.toml. Null means no override.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(inline)]
    client_budgets: Option<ClientBudgets>,
    #[serde(flatten)]
    settings: Settings,
}

pub fn wal_bytes(home: &Path) -> Result<u64> {
    match fs::metadata(home.join("data/anki.db-wal")) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(0),
        Err(e) => Err(Error::internal(e)),
    }
}

pub async fn overview(app: &App) -> Result<Value> {
    // One SQLite statement gives every vault count the same read snapshot.
    let (active, archived, superseded, sections, mutations, pending_jobs): (
        i64,
        i64,
        i64,
        i64,
        i64,
        i64,
    ) = sqlx::query_as(
        "SELECT count(*) FILTER(WHERE status='active'),
                count(*) FILTER(WHERE status='archived'),
                count(*) FILTER(WHERE status='superseded'),
                (SELECT count(*) FROM search_sections),
                (SELECT count(*) FROM activity),
                (SELECT count(*) FROM embedding_jobs)
         FROM memories",
    )
    .fetch_one(app.service.pool())
    .await?;
    let stats = Overview {
        active,
        archived,
        superseded,
        sections,
        mutations,
        pending_jobs,
        recall_tokens: app.recall_tokens.load(Ordering::Relaxed),
        search_count: app.searches.load(Ordering::Relaxed),
        empty_searches: app.empty_searches.load(Ordering::Relaxed),
        backup_last_success: app.last_backup.load(Ordering::Relaxed),
        database_bytes: fs::metadata(app.home.join("data/anki.db"))
            .map_err(Error::internal)?
            .len(),
        wal_bytes: wal_bytes(&app.home)?,
        client_budgets: client_budgets(&app.home).await,
        settings: *app.settings.borrow(),
    };
    Ok(json!(stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn overview_reports_only_explicit_client_budgets() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let _lock = crate::lock(&home).unwrap();
        let app = crate::open(&home, "127.0.0.1:7391".parse().unwrap())
            .await
            .unwrap();
        let path = home.join("config.toml");
        assert!(
            overview(&app)
                .await
                .is_ok_and(|v| v.get("client_budgets").is_none())
        );
        fs::write(
            &path,
            r#"
            [hooks]
            session_budget = 300
            prompt_budget = 0
            remote_identifiers = true
            [mcp]
            max_budget = 100000
            default_limit = 15
            [maintenance.llm]
            model = "private-model"
        "#,
        )
        .unwrap();
        let Ok(stats) = overview(&app).await else {
            panic!("overview failed")
        };
        assert_eq!(
            stats["client_budgets"],
            json!({
                "session_budget":300, "prompt_budget":0, "default_budget":null,
                "max_budget":100000, "default_limit":15
            })
        );
        assert_eq!(stats["default_limit"], 5);
        assert!(!stats.to_string().contains("private-model"));
        assert!(update(&app, json!({"client_budgets":{}})).await.is_err());
        fs::write(path, "[invalid").unwrap();
        assert!(
            overview(&app)
                .await
                .is_ok_and(|v| v.get("client_budgets").is_none())
        );
        app.service.pool().close().await;
    }

    #[tokio::test]
    async fn client_budgets_are_read_only_in_openapi() {
        let doc = crate::docs::openapi().await.0;
        let schemas = &doc["components"]["schemas"];
        let overview = schemas["Overview"]["allOf"].as_array().unwrap();
        let budgets = overview
            .iter()
            .find_map(|s| s["properties"].get("client_budgets"))
            .unwrap();
        for field in [
            "session_budget",
            "prompt_budget",
            "default_budget",
            "max_budget",
            "default_limit",
        ] {
            assert!(budgets.to_string().contains(field));
        }
        assert!(
            schemas["SettingsPatch"]["properties"]
                .get("client_budgets")
                .is_none()
        );
    }

    #[tokio::test]
    async fn invalid_client_values_do_not_hide_valid_overrides() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            r#"
            [hooks]
            session_budget = "private-value"
            prompt_budget = -1
            [mcp]
            default_budget = 128
            max_budget = 100001
            default_limit = 0
        "#,
        )
        .unwrap();
        assert_eq!(
            json!(client_budgets(home.path()).await),
            json!({
                "session_budget":null, "prompt_budget":null, "default_budget":128,
                "max_budget":null, "default_limit":null
            })
        );
    }
}
