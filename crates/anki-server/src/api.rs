use crate::{
    App, auth, backup, docs,
    error::{Error, Result},
    maintenance, settings, transfer, web,
};
use anki_application::{
    Mutation, Operation,
    Operation::{Read, Write},
    QueryKind,
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{MethodFilter, get, on},
};
use serde_json::{Value, json};
use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub const MAX_SEARCH_BUDGET: u64 = anki_domain::MAX_TOKEN_BUDGET as u64;
pub const SEARCH_FIELDS: &str = "query project project_name all_projects limit budget tag kind file symbol branch explain semantic startup include_references";

// Reject ambiguous scope, opt-in and confirmation fields before Value
// collapses duplicate keys. These requests accept only flat objects.
fn flat_body(bytes: &[u8], message: &str) -> Result<Value> {
    use serde::de::{Deserializer, Error as _, MapAccess, Visitor};
    struct Object;
    impl<'de> Visitor<'de> for Object {
        type Value = Value;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<Value, M::Error> {
            let mut fields = serde_json::Map::new();
            while let Some((key, value)) = map.next_entry()? {
                if fields.insert(key, value).is_some() {
                    return Err(M::Error::custom("Repeated field"));
                }
            }
            Ok(Value::Object(fields))
        }
    }
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let malformed = |_| Error::invalid(message);
    let input = de.deserialize_map(Object).map_err(malformed)?;
    de.end().map_err(malformed)?;
    Ok(input)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Login,
    User,
    Owner,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Domain(Operation),
    SignIn,
    Logout,
    Status,
    Updates,
    Metrics,
    MaintenanceStatus,
    MaintenanceTest,
    MaintenancePause,
    MaintenanceResume,
    MaintenanceRun,
    MaintenanceReorganize,
    Overview,
    SettingsUpdate,
    CredentialsList,
    CredentialsCreate,
    CredentialsRevoke,
    Backup,
    EmbeddingsStatus,
    EmbeddingsAction,
    Export,
    Import,
}

use Route::*;

impl Route {
    const fn name(self) -> &'static str {
        match self {
            Domain(operation) => operation.name(),
            SignIn => "login",
            Logout => "logout",
            Status => "status",
            Updates => "updates",
            Metrics => "metrics",
            MaintenanceStatus => "maintenance.status",
            MaintenanceTest => "maintenance.test",
            MaintenancePause => "maintenance.pause",
            MaintenanceResume => "maintenance.resume",
            MaintenanceRun => "maintenance.run",
            MaintenanceReorganize => "maintenance.reorganize",
            Overview => "overview",
            SettingsUpdate => "settings.update",
            CredentialsList => "credentials.list",
            CredentialsCreate => "credentials.create",
            CredentialsRevoke => "credentials.revoke",
            Backup => "backup",
            EmbeddingsStatus => "embeddings.status",
            EmbeddingsAction => "embeddings.action",
            Export => "export",
            Import => "import",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Endpoint {
    pub method: &'static str,
    pub path: &'static str,
    pub op: &'static str,
    pub access: Access,
    route: Route,
}
use Access::*;
macro_rules! routes {
    ($($method:ident $path:literal $route:expr, $access:ident;)*) => {
        pub const ROUTES: &[Endpoint] = &[$(Endpoint {
            method: stringify!($method), path: concat!("/api/1.0", $path),
            op: $route.name(), route: $route, access: $access,
        },)*];
    };
}
routes! {
    POST "/session" SignIn, Login;
    DELETE "/session" Logout, Owner;
    GET "/status" Status, User;
    POST "/capture" Domain(Write(Mutation::Capture)), User;
    GET "/projects" Domain(Read(QueryKind::Projects)), User;
    POST "/projects" Domain(Write(Mutation::Project)), User;
    PATCH "/projects/{id}" Domain(Write(Mutation::RenameProject)), Owner;
    GET "/projects/{id}/deletion-preview" Domain(Read(QueryKind::ProjectDeletionPreview)), Owner;
    DELETE "/projects/{id}" Domain(Write(Mutation::DeleteProject)), Owner;
    GET "/memories" Domain(Read(QueryKind::Memories)), User;
    POST "/memories" Domain(Write(Mutation::Create)), User;
    GET "/memories/{id}" Domain(Read(QueryKind::Get)), User;
    PATCH "/memories/{id}" Domain(Write(Mutation::Update)), User;
    DELETE "/memories/{id}" Domain(Write(Mutation::Purge)), Owner;
    POST "/memories/{id}/purge" Domain(Write(Mutation::Purge)), Owner;
    POST "/memories/{id}/archive" Domain(Write(Mutation::Archive)), User;
    POST "/memories/{id}/restore" Domain(Write(Mutation::Restore)), User;
    GET "/memories/{id}/revisions" Domain(Read(QueryKind::Revisions)), User;
    POST "/search" Domain(Operation::Search), User;
    POST "/recall" Domain(Operation::Recall), User;
    GET "/graph" Domain(Read(QueryKind::Graph)), User;
    GET "/graph/overview" Domain(Read(QueryKind::Overview)), User;
    POST "/relations" Domain(Write(Mutation::Link)), User;
    DELETE "/relations" Domain(Write(Mutation::Unlink)), User;
    GET "/maintenance/review" Domain(Read(QueryKind::Review)), User;
    POST "/maintenance/merge" Domain(Write(Mutation::Merge)), User;
    POST "/maintenance/undo" Domain(Write(Mutation::Undo)), User;
    GET "/activity" Domain(Read(QueryKind::Activity)), User;
    GET "/metrics" Metrics, Owner;
    GET "/admin/maintenance" MaintenanceStatus, Owner;
    POST "/admin/maintenance/test" MaintenanceTest, Owner;
    POST "/admin/maintenance/pause" MaintenancePause, Owner;
    POST "/admin/maintenance/resume" MaintenanceResume, Owner;
    POST "/admin/maintenance/run" MaintenanceRun, Owner;
    POST "/admin/maintenance/reorganize" MaintenanceReorganize, Owner;
    GET "/admin/overview" Overview, Owner;
    GET "/admin/updates" Updates, Owner;
    PUT "/admin/settings" SettingsUpdate, Owner;
    GET "/admin/credentials" CredentialsList, Owner;
    POST "/admin/credentials" CredentialsCreate, Owner;
    DELETE "/admin/credentials/{id}" CredentialsRevoke, Owner;
    POST "/admin/backup" Backup, Owner;
    POST "/admin/reindex" Domain(Operation::Reindex), Owner;
    GET "/admin/embeddings" EmbeddingsStatus, Owner;
    POST "/admin/embeddings/{action}" EmbeddingsAction, Owner;
    GET "/admin/export" Export, Owner;
    POST "/admin/import" Import, Owner;
}
impl Endpoint {
    pub fn conditional(self) -> bool {
        matches!(
            self.route,
            Domain(Write(
                Mutation::Update | Mutation::Archive | Mutation::Restore | Mutation::Purge
            ))
        )
    }
    pub fn idempotent(self) -> bool {
        matches!(
            self.route,
            Domain(Write(
                Mutation::Create | Mutation::Merge | Mutation::Capture
            ))
        )
    }
    pub fn maintenance_action(self) -> Option<&'static str> {
        self.path.strip_prefix("/api/1.0/admin/maintenance/")
    }
    pub fn explicit_purge(self) -> bool {
        self.route == Domain(Write(Mutation::Purge))
            && self.method == "POST"
            && self.access == Owner
    }
    pub fn application_write(self) -> bool {
        matches!(self.route, Domain(Write(_) | Operation::Reindex) | Import)
    }
}

pub fn router(app: App) -> Router {
    let mut router = Router::new();
    for &endpoint in ROUTES {
        let filter =
            MethodFilter::try_from(Method::from_bytes(endpoint.method.as_bytes()).unwrap())
                .unwrap();
        router = router.route(
            endpoint.path,
            on(filter, move |State(app): State<App>, request: Request| {
                dispatch(app, endpoint, request)
            }),
        );
    }
    router
        .route("/health", get(health))
        .route("/healthz", get(health))
        .route("/ready", get(ready))
        .route("/readyz", get(ready))
        .route("/api/1.0/health", get(health))
        .route("/api/1.0/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/api/1.0/openapi.json", get(docs::openapi))
        .route("/openapi.json", get(docs::openapi))
        .method_not_allowed_fallback(|| async {
            Error::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
                "Unsupported HTTP method",
            )
        })
        .fallback(web::assets)
        .layer(middleware::from_fn_with_state(app.clone(), observe))
        .with_state(app)
}

async fn health() -> Json<Value> {
    Json(json!({"status":"ok"}))
}
async fn ready(State(app): State<App>) -> Result<Json<Value>> {
    if !matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            sqlx::query("SELECT id FROM memories LIMIT 1").execute(app.service.pool())
        )
        .await,
        Ok(Ok(_))
    ) {
        return Err(Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "not_ready",
            "Database unavailable",
        ));
    }
    Ok(Json(json!({"status":"ready"})))
}

async fn observe(State(app): State<App>, request: Request, next: Next) -> Response {
    let start = Instant::now();
    let request_id = Uuid::new_v4().to_string();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let method = request.method().clone();
    let mut response = match (app.auth.host(request.headers()), app.slots.try_acquire()) {
        (Err(e), _) => e.into_response(),
        (_, Err(_)) => Error::new(
            StatusCode::TOO_MANY_REQUESTS,
            "busy",
            "Too many concurrent requests",
        )
        .into_response(),
        (Ok(_), Ok(_permit)) => next.run(request).await,
    };
    app.requests.fetch_add(1, Ordering::Relaxed);
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        app.errors.fetch_add(1, Ordering::Relaxed);
    }
    app.latency_us
        .fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
    tracing::info!(%request_id,%method,%route,status=status.as_u16(),elapsed_ms=start.elapsed().as_millis(),"HTTP request");
    let headers = response.headers_mut();
    headers.insert("x-request-id", request_id.parse().unwrap());
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    headers.insert(header::CONTENT_SECURITY_POLICY,"default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'".parse().unwrap());
    headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    response
}

async fn metrics(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    app.auth
        .authenticate(app.service.pool(), &headers, false)
        .await?
        .require_owner()?;
    render_metrics(&app).await
}
async fn render_metrics(app: &App) -> Result<Response> {
    let requests = app.requests.load(Ordering::Relaxed);
    let errors = app.errors.load(Ordering::Relaxed);
    let backups = app.backup_failures.load(Ordering::Relaxed);
    let last_backup = app.last_backup.load(Ordering::Relaxed);
    let elapsed = app.latency_us.load(Ordering::Relaxed) as f64 / 1e6;
    let tokens = app.recall_tokens.load(Ordering::Relaxed);
    let reindexes = app.reindexes.load(Ordering::Relaxed);
    let searches = app.searches.load(Ordering::Relaxed);
    let empty = app.empty_searches.load(Ordering::Relaxed);
    let search_seconds = app.search_us.load(Ordering::Relaxed) as f64 / 1e6;
    let writes = app.writes.load(Ordering::Relaxed);
    let write_seconds = app.write_us.load(Ordering::Relaxed) as f64 / 1e6;
    let wal = settings::wal_bytes(&app.home)?;
    let (indexed, sections, pending): (i64, i64, i64) = sqlx::query_as(
        "SELECT count(DISTINCT memory_id), count(*),
                (SELECT count(*) FROM embedding_jobs) FROM search_sections",
    )
    .fetch_one(app.service.pool())
    .await?;
    let text = format!(
        "# TYPE anki_http_requests_total counter
anki_http_requests_total {requests}
# TYPE anki_http_errors_total counter
anki_http_errors_total {errors}
# TYPE anki_http_request_duration_seconds summary
anki_http_request_duration_seconds_sum {elapsed}
anki_http_request_duration_seconds_count {requests}
# TYPE anki_searches_total counter
anki_searches_total {searches}
# TYPE anki_empty_searches_total counter
anki_empty_searches_total {empty}
# TYPE anki_search_duration_seconds summary
anki_search_duration_seconds_sum {search_seconds}
anki_search_duration_seconds_count {searches}
# TYPE anki_db_write_duration_seconds summary
anki_db_write_duration_seconds_sum {write_seconds}
anki_db_write_duration_seconds_count {writes}
# TYPE anki_wal_bytes gauge
anki_wal_bytes {wal}
# TYPE anki_index_pending_jobs gauge
anki_index_pending_jobs {pending}
# TYPE anki_recall_tokens_total counter
anki_recall_tokens_total {tokens}
# TYPE anki_backup_failures_total counter
anki_backup_failures_total {backups}
# TYPE anki_last_backup_timestamp_seconds gauge
anki_last_backup_timestamp_seconds {last_backup}
# TYPE anki_indexed_memories gauge
anki_indexed_memories {indexed}
# TYPE anki_index_sections gauge
anki_index_sections {sections}
# TYPE anki_reindexes_total counter
anki_reindexes_total {reindexes}
"
    );
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        text,
    )
        .into_response())
}

fn required<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next().ok_or_else(|| {
        if name == "if-match" {
            Error::new(
                StatusCode::PRECONDITION_REQUIRED,
                "precondition_required",
                "If-Match is required",
            )
        } else {
            Error::invalid("Idempotency-Key is required")
        }
    })?;
    if values.next().is_some() {
        return Err(Error::invalid("Duplicate header"));
    }
    value.to_str().map_err(|_| Error::invalid("Invalid header"))
}

fn validate(endpoint: Endpoint, headers: &HeaderMap, input: &mut Value, path: &str) -> Result<()> {
    let object = input
        .as_object()
        .ok_or_else(|| Error::invalid("Expected a JSON object"))?;
    for key in [
        "actor",
        "created_by",
        "updated_by",
        "created_at",
        "updated_at",
        "expected_revision",
        "idempotency_key",
        "owner",
        "is_owner",
    ] {
        if object.contains_key(key) {
            return Err(Error::invalid("Reserved input field"));
        }
    }
    if let Some(confirm) = object.get("confirm_merged_source")
        && (!endpoint.explicit_purge() || !confirm.is_boolean())
    {
        return Err(Error::invalid(
            "confirm_merged_source is a boolean allowed only on POST /memories/{id}/purge",
        ));
    }
    let allowed = match endpoint.route {
        Domain(Write(Mutation::Purge)) => Some("confirm_merged_source"),
        SignIn => Some("token"),
        CredentialsCreate => Some("name"),
        Backup => Some("action path"),
        Domain(Operation::Search | Operation::Recall) => Some(SEARCH_FIELDS),
        EmbeddingsAction
        | EmbeddingsStatus
        | Status
        | Updates
        | Logout
        | Domain(Operation::Reindex)
        | CredentialsRevoke
        | CredentialsList
        | Metrics
        | Domain(Read(QueryKind::Projects | QueryKind::ProjectDeletionPreview))
        | Export
        | Overview
        | MaintenanceStatus => Some(""),
        _ if endpoint.maintenance_action().is_some() => Some(""),
        // Application commands with typed fields validate their own schema.
        _ => None,
    };
    if let Some(fields) = allowed
        && object
            .keys()
            .any(|k| !fields.split_whitespace().any(|field| field == k))
    {
        return Err(Error::invalid("Unexpected input field"));
    }
    if object.contains_key("id") && endpoint.route != Domain(Write(Mutation::Undo)) {
        return Err(Error::invalid("Unexpected id field"));
    }
    if endpoint.conditional() {
        let rev = required(headers, "if-match")?
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .filter(|s| s.bytes().all(|c| c.is_ascii_digit()))
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|v| *v > 0)
            .ok_or_else(|| Error::invalid("If-Match must be a quoted positive revision"))?;
        input["expected_revision"] = json!(rev);
    }
    if endpoint.idempotent() {
        let key = Uuid::parse_str(required(headers, "idempotency-key")?)
            .map_err(|_| Error::invalid("Idempotency-Key must be a UUID"))?;
        input["idempotency_key"] = json!(key.to_string());
    }
    let relation = matches!(
        endpoint.route,
        Domain(Write(Mutation::Link | Mutation::Unlink))
    );
    if endpoint.route == Domain(Write(Mutation::Merge))
        || (relation && input["relation"] == "supersedes")
    {
        for field in ["source_revision", "target_revision"] {
            if input[field].as_i64().is_none_or(|v| v <= 0) {
                return Err(Error::invalid(
                    "source_revision and target_revision must be positive integers",
                ));
            }
        }
    }
    if relation
        && input["relation"] != "supersedes"
        && (input.get("source_revision").is_some() || input.get("target_revision").is_some())
    {
        return Err(Error::invalid("Only supersedes accepts relation revisions"));
    }
    if endpoint.route == Domain(Write(Mutation::Restore))
        && input
            .get("revision")
            .is_some_and(|v| v.as_i64().is_none_or(|n| n <= 0))
    {
        return Err(Error::invalid("Invalid historical revision"));
    }
    for (segment, value) in endpoint.path.split('/').zip(path.split('/')) {
        if let Some(key) = segment.strip_prefix('{').and_then(|v| v.strip_suffix('}')) {
            if value.len() > 128
                || !value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                || input.get(key).is_some()
            {
                return Err(Error::invalid("Invalid path parameter"));
            }
            input[key] = json!(value);
        }
    }
    Ok(())
}

async fn dispatch(app: App, endpoint: Endpoint, request: Request) -> Result<Response> {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    let route = endpoint.route;
    let read = endpoint.method == "GET";
    let pool = app.service.pool();
    let actor = if endpoint.access == Login {
        None
    } else {
        let actor = app.auth.authenticate(pool, headers, !read).await?;
        if endpoint.access == Owner {
            actor.require_owner()?;
        }
        Some(actor)
    };
    // Reserve capacity before buffering large transfer requests.
    let _transfer = if matches!(route, Export | Import) {
        Some(app.transfer_lock.try_lock().map_err(|_| {
            Error::new(
                StatusCode::CONFLICT,
                "busy",
                "Another transfer is in progress",
            )
        })?)
    } else {
        None
    };
    let mut input = json!({});
    if read {
        let pairs: Vec<(String, String)> =
            serde_urlencoded::from_str(parts.uri.query().unwrap_or_default())
                .map_err(|_| Error::invalid("Invalid query"))?;
        for (k, v) in pairs {
            if input.get(&k).is_some() {
                return Err(Error::invalid("Duplicate query parameter"));
            }
            input[&k] = Value::String(v);
        }
    } else {
        if parts.uri.query().is_some() {
            return Err(Error::invalid("Use a JSON body for mutations"));
        }
        let limit = match route {
            Import => transfer::ARCHIVE_LIMIT,
            SignIn | SettingsUpdate => 4096,
            Domain(Write(Mutation::Capture)) => 128 * 1024,
            _ if endpoint.maintenance_action().is_some() => 4096,
            _ => 1024 * 1024,
        };
        let bytes = tokio::time::timeout(Duration::from_secs(30), to_bytes(body, limit))
            .await
            .map_err(|_| {
                Error::new(
                    StatusCode::REQUEST_TIMEOUT,
                    "timeout",
                    "Request body timeout",
                )
            })?
            .map_err(|_| {
                Error::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "payload_too_large",
                    "Cannot read request within size limit",
                )
            })?;
        if !bytes.is_empty() {
            if !headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.split(';').next())
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
            {
                return Err(Error::new(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "unsupported_media_type",
                    "Expected application/json",
                ));
            }
            input = if route == Domain(Write(Mutation::Capture)) {
                anki_application::parse_capture_json(&bytes)?
            } else if matches!(route, Domain(Operation::Search | Operation::Recall)) {
                flat_body(&bytes, "Invalid search request")?
            } else if matches!(
                route,
                Domain(Write(Mutation::RenameProject | Mutation::DeleteProject))
            ) {
                flat_body(&bytes, "Invalid project request")?
            } else if route == Domain(Write(Mutation::Restore)) {
                flat_body(&bytes, "Invalid restore request")?
            } else {
                serde_json::from_slice(&bytes).map_err(|_| Error::invalid("Invalid JSON"))?
            };
        }
    }
    validate(endpoint, headers, &mut input, parts.uri.path())?;
    if route == SignIn {
        return app.auth.login(
            headers,
            input["token"].as_str().ok_or_else(Error::unauthorized)?,
        );
    }
    let actor = actor.expect("all non-login operations require authentication");
    let search = matches!(route, Domain(Operation::Search | Operation::Recall));
    if search {
        let defaults = *app.settings.borrow();
        if input["limit"].is_null() {
            input["limit"] = json!(defaults.default_limit);
        }
        if input["budget"].is_null() {
            input["budget"] = json!(defaults.default_token_budget);
        } else if input["budget"]
            .as_u64()
            .is_some_and(|budget| budget > MAX_SEARCH_BUDGET)
        {
            return Err(Error::invalid(&format!(
                "Search and recall budgets cannot exceed {MAX_SEARCH_BUDGET} tokens"
            )));
        }
    }
    let database_write = (endpoint.application_write()
        && (route != Domain(Write(Mutation::Merge)) || input["preview"] == false))
        || matches!(route, CredentialsCreate | CredentialsRevoke);
    let started = Instant::now();
    let mut value = match route {
        SignIn => unreachable!("login handled before actor extraction"),
        Logout => return app.auth.logout(headers),
        Status => {
            json!({"version":env!("CARGO_PKG_VERSION"),"api_version":"1.0","status":"ok","actor":actor.0,"capture":true,"maintenance":false,"background_maintenance":true})
        }
        Metrics => return render_metrics(&app).await,
        Updates => {
            let latest = if app.config.server.check_for_updates {
                app.updates.latest_tag().await
            } else {
                None
            };
            json!({"installed_version":env!("CARGO_PKG_VERSION"),"latest_tag":latest})
        }
        Overview => settings::overview(&app).await?,
        SettingsUpdate => settings::update(&app, input).await?,
        CredentialsList | CredentialsCreate | CredentialsRevoke => {
            auth::credentials(pool, endpoint.op, &input).await?
        }
        Backup => backup::admin(&app, &input).await?,
        Export => {
            return Ok((
                [(header::CONTENT_TYPE, "application/json")],
                transfer::export(pool, transfer::ARCHIVE_LIMIT).await?,
            )
                .into_response());
        }
        Import => {
            let archive = serde_json::from_value(input)
                .map_err(|_| Error::invalid("Expected Anki JSON export"))?;
            json!(app.service.import(&actor.0, archive).await?)
        }
        EmbeddingsStatus | EmbeddingsAction => {
            let action = if read {
                "status"
            } else {
                input["action"].as_str().unwrap_or_default()
            };
            if !matches!(
                action,
                "status" | "install" | "enable" | "disable" | "rebuild" | "remove"
            ) {
                return Err(Error::invalid("Unknown embedding action"));
            }
            anki_retrieval::embeddings(pool, &app.home, action)
                .await
                .map_err(|_| {
                    Error::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "embeddings_unavailable",
                        "Embedding operation failed",
                    )
                })?
        }
        MaintenanceStatus => maintenance::status(&app).await?,
        MaintenanceTest
        | MaintenancePause
        | MaintenanceResume
        | MaintenanceRun
        | MaintenanceReorganize => {
            maintenance::control(
                &app,
                endpoint.maintenance_action().expect("maintenance route"),
            )
            .await?
        }
        Domain(operation) => app.service.dispatch(&actor.0, operation, input).await?,
    };
    if search {
        app.searches.fetch_add(1, Ordering::Relaxed);
        app.search_us
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        if value["results"].as_array().is_some_and(Vec::is_empty) {
            app.empty_searches.fetch_add(1, Ordering::Relaxed);
        }
    } else if database_write {
        app.writes.fetch_add(1, Ordering::Relaxed);
        app.write_us
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
    if route == Domain(Operation::Recall) {
        value["maintenance"] = json!(false);
        value["background_maintenance"] = json!(true);
        value["capture"] = json!(true);
        app.recall_tokens.fetch_add(
            value["budget"]["used"].as_u64().unwrap_or_default(),
            Ordering::Relaxed,
        );
    }
    if route == Domain(Write(Mutation::Capture)) && app.config.maintenance.enabled {
        app.maintenance.wake.notify_one();
    }
    if route == Domain(Operation::Reindex) {
        app.reindexes.fetch_add(1, Ordering::Relaxed);
    }
    let revision = value["revision"].as_i64();
    let mut response = Json(value).into_response();
    if let Some(n) = revision {
        response
            .headers_mut()
            .insert(header::ETAG, format!("\"{n}\"").parse().unwrap());
    }
    Ok(response)
}
