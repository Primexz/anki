//! Shared authenticated client. Only the home config may select an endpoint.
use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Method, Url,
    header::{AUTHORIZATION, HeaderValue, IF_MATCH},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    env, fs,
    io::{ErrorKind, Read},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

pub mod capture;
pub mod git;
pub use anki_domain::{MAX_TOKEN_BUDGET, budget, markdown_section};

pub const DEFAULT_BIND: &str = "127.0.0.1:7391";
pub const DEFAULT_URL: &str = "http://127.0.0.1:7391";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Full,
    Client,
}

impl Profile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Full => "anki-full",
            Self::Client => "anki-client",
        }
    }

    pub fn home(self) -> Result<PathBuf> {
        let folder = match self {
            Self::Full => ".anki",
            Self::Client => ".anki-client",
        };
        let dir = match env::var_os("ANKI_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => env::home_dir().context("set ANKI_HOME")?.join(folder),
        };
        check_home(&dir)?;
        Ok(dir)
    }
}

fn check_home(dir: &Path) -> Result<()> {
    ensure!(dir.is_absolute(), "ANKI_HOME must be absolute");
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            ensure!(meta.is_dir(), "ANKI_HOME must be a regular directory");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    meta.permissions().mode() & 0o022 == 0,
                    "ANKI_HOME must not be writable by other users"
                );
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum FileKind {
    Project,
    GitMarker,
    Config,
    Token,
    Receipts,
}

fn read_local(path: &Path, kind: FileKind) -> Result<Option<String>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let limit = match kind {
        FileKind::Project => 16 * 1024,
        FileKind::Config => 1024 * 1024,
        FileKind::Token | FileKind::GitMarker => 4096,
        FileKind::Receipts => 32 * 1024,
    };
    ensure!(meta.is_file(), "{} must be a regular file", path.display());
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.read(true).open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "{} must be a regular file", path.display());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match kind {
            FileKind::Token | FileKind::Receipts => ensure!(
                meta.mode() & 0o077 == 0 && meta.nlink() == 1,
                "restrict permissions on {} to 0600 and remove hard links",
                path.display()
            ),
            FileKind::Config => ensure!(
                meta.mode() & 0o022 == 0,
                "{} is writable by other users",
                path.display()
            ),
            FileKind::Project | FileKind::GitMarker => (),
        }
    }
    ensure!(
        meta.len() <= limit,
        "{} exceeds {} bytes",
        path.display(),
        limit
    );
    let mut data = String::new();
    file.take(limit + 1).read_to_string(&mut data)?;
    ensure!(
        data.len() as u64 <= limit,
        "{} exceeds {} bytes",
        path.display(),
        limit
    );
    Ok(Some(data))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub client: ClientConfig,
    pub server: ServerConfig,
    pub capture: CaptureConfig,
    pub automation: AutomationConfig,
    pub hooks: HooksConfig,
    pub mcp: McpConfig,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutomationConfig {
    pub mode: AutomationMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationMode {
    #[default]
    #[serde(alias = "full")]
    Capture,
    Off,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    pub enabled: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ClientConfig {
    pub url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub bind: Option<SocketAddr>,
}

/// Keep the trusted-file checks even with --bind, but never deserialize
/// client settings just to start the server.
pub fn server_bind(dir: &Path, explicit: Option<SocketAddr>) -> Result<SocketAddr> {
    #[derive(Deserialize)]
    struct Binding {
        #[serde(default)]
        server: ServerConfig,
    }

    check_home(dir)?;
    let path = dir.join("config.toml");
    let raw = read_local(&path, FileKind::Config)?;
    if let Some(address) = explicit {
        return Ok(address);
    }
    if let Some(raw) = raw {
        let binding: Binding =
            toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid {}", path.display()))?;
        if let Some(address) = binding.server.bind {
            return Ok(address);
        }
    }
    Ok(DEFAULT_BIND.parse()?)
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    pub default_budget: usize,
    pub max_budget: usize,
    pub default_limit: usize,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            default_budget: budget::DEFAULT_MCP_BUDGET,
            max_budget: budget::DEFAULT_MCP_MAX_BUDGET,
            default_limit: budget::DEFAULT_MCP_LIMIT,
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    pub session_start: Option<bool>,
    pub user_prompt_submit: Option<bool>,
    pub pre_compact: Option<bool>,
    pub compact: Option<bool>,
    pub stop: Option<bool>,
    pub remote_identifiers: bool,
    pub session_budget: usize,
    pub prompt_budget: usize,
    pub timeout_ms: Option<u64>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            session_start: None,
            user_prompt_submit: None,
            pre_compact: None,
            compact: None,
            stop: None,
            remote_identifiers: false,
            session_budget: budget::DEFAULT_SESSION_BUDGET,
            prompt_budget: budget::DEFAULT_PROMPT_BUDGET,
            timeout_ms: None,
        }
    }
}

impl Config {
    pub fn budgets(&self) -> Value {
        serde_json::json!({
            "hooks": {"session_budget": self.hooks.session_budget, "prompt_budget": self.hooks.prompt_budget},
            "mcp": self.mcp,
        })
    }

    pub fn load(dir: &Path) -> Result<Self> {
        check_home(dir)?;
        let path = dir.join("config.toml");
        match read_local(&path, FileKind::Config)? {
            Some(raw) => {
                let config: Self = toml::from_str(&raw)
                    .map_err(|_| anyhow::anyhow!("invalid {}", path.display()))?;
                ensure!(
                    budget::HOOK_BUDGET.contains(&config.hooks.session_budget)
                        && budget::HOOK_BUDGET.contains(&config.hooks.prompt_budget),
                    "hooks.session_budget and hooks.prompt_budget must be 0–100000"
                );
                let mcp = config.mcp;
                ensure!(
                    budget::MCP_BUDGET.contains(&mcp.max_budget)
                        && budget::MCP_BUDGET.contains(&mcp.default_budget)
                        && mcp.default_budget <= mcp.max_budget,
                    "mcp budgets must satisfy 128 <= default_budget <= max_budget <= 100000"
                );
                ensure!(
                    budget::SEARCH_LIMIT.contains(&mcp.default_limit),
                    "mcp.default_limit must be 1–100"
                );
                Ok(config)
            }
            None => Ok(Self::default()),
        }
    }
}

#[derive(Deserialize)]
struct ProjectFile {
    project: ProjectId,
}
#[derive(Deserialize)]
struct ProjectId {
    id: String,
}

pub fn project_in(start: &Path) -> Result<Option<String>> {
    for dir in start.ancestors() {
        let path = dir.join(".anki.toml");
        match read_local(&path, FileKind::Project)? {
            Some(raw) => {
                let file: ProjectFile = toml::from_str(&raw)
                    .map_err(|_| anyhow::anyhow!("invalid {}", path.display()))?;
                segment(&file.project.id)
                    .with_context(|| format!("invalid project id in {}", path.display()))?;
                return Ok(Some(file.project.id));
            }
            None => continue,
        }
    }
    capture::worktree_project(start)
}

pub fn project() -> Option<String> {
    project_in(&env::current_dir().ok()?).ok().flatten()
}

fn credential(dir: &Path, agent: bool) -> Result<String> {
    if let Some(value) = env::var_os("ANKI_TOKEN") {
        return value
            .into_string()
            .map_err(|_| anyhow::anyhow!("invalid ANKI_TOKEN"));
    }
    let file = dir.join(if agent { "agent.token" } else { "owner.token" });
    let secret = read_local(&file, FileKind::Token)?.with_context(|| {
        if agent {
            format!("missing {}. Use anki-client connect <url> for a remote client or anki-full token create editor --save for a local agent", file.display())
        } else {
            format!("set ANKI_TOKEN or provision {}", file.display())
        }
    })?;
    Ok(secret.trim().to_owned())
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base: String,
    auth: HeaderValue,
    loopback: bool,
}

#[derive(Deserialize)]
struct ApiFailure {
    error: ApiError,
}
#[derive(Debug, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
}
impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ApiError {}

fn request_timeout(method: &Method, path: &str) -> Duration {
    let seconds = match (method.as_str(), path) {
        ("POST", "/capture") => 3,
        (
            "POST",
            "/admin/maintenance/test" | "/admin/maintenance/run" | "/admin/maintenance/reorganize",
        ) => 60 * 60,
        ("POST", "/admin/reindex") => 2 * 60 * 60,
        ("POST", "/admin/backup" | "/admin/import") => 60 * 60,
        ("POST", "/admin/embeddings/install") => 30 * 60,
        _ => 60,
    };
    Duration::from_secs(seconds)
}

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

impl Client {
    pub fn from_home(dir: &Path, agent: bool) -> Result<Self> {
        check_home(dir)?;
        // Read a consistent URL/token pair while connect may replace them.
        #[cfg(unix)]
        let _lock = if dir.is_dir() {
            let directory = fs::File::open(dir)?;
            directory.lock_shared()?;
            Some(directory)
        } else {
            None
        };
        let url = match env::var("ANKI_URL") {
            Ok(url) => url,
            Err(env::VarError::NotPresent) => Config::load(dir)?
                .client
                .url
                .unwrap_or_else(|| DEFAULT_URL.to_owned()),
            Err(_) => bail!("invalid ANKI_URL"),
        };
        let token = credential(dir, agent)?;
        ensure!(
            !agent || !token.starts_with("anki_owner_"),
            "expected an agent token"
        );
        Self::connect(&url, &token)
    }

    pub fn origin(endpoint: &str) -> Result<Url> {
        let url = Url::parse(endpoint).context("invalid server URL")?;
        let host = url.host_str().context("missing server host")?;
        let local = is_loopback(host);
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && local),
            "use HTTPS for a remote Anki server"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "remove user info, query or fragment from server URL"
        );
        ensure!(
            url.path() == "/",
            "use the server origin without /api/1.0 or a path"
        );
        Ok(url)
    }

    pub fn connect(endpoint: &str, token: &str) -> Result<Self> {
        let url = Self::origin(endpoint)?;
        let host = url.host_str().context("missing server host")?;
        let local = is_loopback(host);
        ensure!(
            !token.is_empty() && token.bytes().all(|c| c.is_ascii_graphic()),
            "invalid Anki token"
        );
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))?;
        auth.set_sensitive(true);
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5));
        if local {
            builder = builder.no_proxy();
            if host == "localhost" {
                // Keep this classification true even with a custom DNS resolver.
                builder = builder
                    .resolve_to_addrs("localhost", &["127.0.0.1:0".parse()?, "[::1]:0".parse()?]);
            }
        }
        Ok(Self {
            http: builder.build()?,
            loopback: local,
            auth,
            base: format!("{}/api/1.0", url.as_str().trim_end_matches('/')),
        })
    }

    /// True only when this client is confined to loopback. No config reread.
    pub fn is_loopback(&self) -> bool {
        self.loopback
    }

    /// Reject known agent credentials early. The server verifies the owner,
    /// including custom owner tokens that have no standard prefix.
    pub fn reject_agent_token(&self) -> Result<()> {
        ensure!(
            !self.auth.as_bytes().starts_with(b"Bearer anki_agent_"),
            "expected an owner token"
        );
        Ok(())
    }

    pub async fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        revision: Option<u64>,
    ) -> Result<Value> {
        self.send(method, path, body.as_ref(), revision, None).await
    }

    pub async fn send<T: DeserializeOwned, B: Serialize + ?Sized>(
        &self,
        method: &str,
        path: &str,
        body: Option<&B>,
        revision: Option<u64>,
        key: Option<Uuid>,
    ) -> Result<T> {
        ensure!(
            path.starts_with('/') && !path.contains('#'),
            "expected a relative API path"
        );
        let method: Method = method.parse()?;
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .header(AUTHORIZATION, self.auth.clone())
            .timeout(request_timeout(&method, path));
        if let Some(value) = body {
            req = req.json(value);
        }
        if let Some(rev) = revision {
            req = req.header(IF_MATCH, format!("\"{rev}\""));
        }
        if method == Method::POST && matches!(path, "/memories" | "/maintenance/merge" | "/capture")
        {
            req = req.header(
                "Idempotency-Key",
                key.unwrap_or_else(Uuid::new_v4).to_string(),
            );
        }
        let res = req.send().await.map_err(reqwest::Error::without_url)?;
        let status = res.status();
        let data = res.bytes().await.map_err(reqwest::Error::without_url)?;
        if !status.is_success() {
            if let Ok(failure) = serde_json::from_slice::<ApiFailure>(&data) {
                return Err(failure.error.into());
            }
            bail!("Anki server returned HTTP {status}");
        }
        serde_json::from_slice(if data.is_empty() { b"null" } else { &data })
            .context("invalid response from Anki server")
    }
}

mod models;
pub use models::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    #[test]
    fn longer_deadlines_are_limited_to_owner_maintenance() {
        for (method, path, seconds) in [
            (Method::POST, "/admin/reindex", 7200),
            (Method::POST, "/admin/backup", 3600),
            (Method::POST, "/admin/import", 3600),
            (Method::POST, "/admin/embeddings/install", 1800),
            (Method::GET, "/admin/reindex", 60),
            (Method::POST, "/admin/credentials", 60),
            (Method::POST, "/search", 60),
            (Method::POST, "/recall", 60),
            (Method::POST, "/capture", 3),
            (Method::POST, "/admin/maintenance/run", 3600),
            (Method::POST, "/admin/maintenance/test", 3600),
            (Method::POST, "/memories", 60),
            (Method::GET, "/memories/mem_1", 60),
        ] {
            assert_eq!(request_timeout(&method, path).as_secs(), seconds, "{path}");
        }
    }

    #[test]
    fn client_budget_defaults_overrides_and_bounds() -> Result<()> {
        let home = tempfile::tempdir()?;
        let load = || Config::load(home.path());
        let file = home.path().join("config.toml");
        assert_eq!(
            load()?.budgets(),
            serde_json::json!({
                "mcp":{"default_budget":2000,"max_budget":16000,"default_limit":10},
                "hooks":{"session_budget":1000,"prompt_budget":500}
            })
        );
        fs::write(
            &file,
            "[hooks]\nprompt_budget=0\nsession_budget=300\n[mcp]\ndefault_budget=128\nmax_budget=100000\ndefault_limit=100",
        )?;
        let config = load()?;
        assert_eq!(config.hooks.prompt_budget, 0);
        assert_eq!(config.hooks.session_budget, 300);
        assert_eq!(config.mcp.default_budget, 128);
        assert_eq!(config.mcp.max_budget, 100000);
        for bad in [
            "[hooks]\nprompt_budget=-1",
            "[hooks]\nsession_budget=100001",
            "[mcp]\ndefault_limit=0",
            "[mcp]\ndefault_limit=101",
            "[mcp]\nmax_budget=100001",
            "[mcp]\ndefault_budget=127",
            "[mcp]\nmax_budget=5000\ndefault_budget=5001",
        ] {
            fs::write(&file, bad)?;
            assert!(load().is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn config_is_trusted_and_project_is_bounded() -> Result<()> {
        assert!(check_home(Path::new(".anki")).is_err());
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let child = root.join("nested");
        fs::create_dir(&child)?;
        let config = root.join("config.toml");
        fs::write(
            &config,
            "[client]\nurl='https://anki.example.org'\n[server]\nbind='127.0.0.1:3100'",
        )?;
        let settings = Config::load(root)?;
        assert_eq!(settings.server.bind.unwrap().port(), 3100);
        assert_eq!(
            settings.client.url.as_deref(),
            Some("https://anki.example.org")
        );
        fs::write(root.join(".anki.toml"), "[project]\nid='parent'")?;
        assert_eq!(project_in(&child)?.as_deref(), Some("parent"));
        let file = child.join(".anki.toml");
        let project = "[project]\nid='child'\n";
        fs::write(
            &file,
            format!("{}{}", project, " ".repeat(16384 - project.len())),
        )?;
        assert_eq!(project_in(&child)?.as_deref(), Some("child"));
        fs::OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(b" ")?;
        assert!(project_in(&child).is_err());
        fs::remove_file(&file)?;
        fs::create_dir(&file)?;
        assert!(project_in(&child).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::remove_dir(&file)?;
            symlink(root.join(".anki.toml"), &file)?;
            assert!(project_in(&child).is_err());
            fs::remove_file(&config)?;
            symlink(root.join(".anki.toml"), &config)?;
            assert!(Config::load(root).is_err());
            assert!(server_bind(root, Some(DEFAULT_BIND.parse()?)).is_err());
            symlink(root, child.join("link"))?;
            assert!(check_home(&child.join("link")).is_err());
        }
        Ok(())
    }

    #[test]
    fn loopback_is_bound_to_the_actual_client() -> Result<()> {
        for endpoint in ["http://localhost:7391", "http://127.1.2.3", "https://[::1]"] {
            assert!(Client::connect(endpoint, "dummy")?.clone().is_loopback());
        }
        for endpoint in [
            "https://localhost.example.org",
            "https://[::2]",
            "https://10.1.1.1",
        ] {
            assert!(!Client::connect(endpoint, "dummy")?.is_loopback());
        }
        Ok(())
    }

    #[test]
    fn reject_unsafe_endpoint_and_paths() {
        for url in [
            "http://example.org",
            "https://guest@example.org",
            "http://localhost?x=y",
            "file:///tmp",
        ] {
            assert!(Client::connect(url, "fake").is_err());
        }
        for id in ["../admin", "?token", "ab/c", ""] {
            assert!(segment(id).is_err());
        }
        assert!(Client::connect("http://127.0.0.1:7391", "bad\nvalue").is_err());
    }

    #[tokio::test]
    async fn headers_and_api_errors() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let client = Client::connect(&format!("http://{}", listener.local_addr()?), "dummy")?;
        let supplied = Uuid::new_v4();
        let worker = std::thread::spawn(move || -> Result<()> {
            let mut expected_capture_key = Some(supplied);
            for path in [
                "/memories",
                "/maintenance/merge",
                "/admin/maintenance/run",
                "/admin/maintenance/test",
                "/memories/mem_1",
                "/capture",
                "/capture",
            ] {
                let (mut stream, _) = listener.accept()?;
                let mut reader = BufReader::new(&stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    ensure!(reader.read_line(&mut headers)? > 0);
                }
                let headers = headers.to_ascii_lowercase();
                assert!(headers.contains(&format!(" /api/1.0{path} ")));
                assert!(headers.contains("authorization: bearer dummy\r\n"));
                if path.ends_with("mem_1") {
                    assert!(headers.contains("if-match: \"5\"\r\n"));
                } else if matches!(path, "/admin/maintenance/run" | "/admin/maintenance/test") {
                    assert!(!headers.contains("idempotency-key:"));
                } else {
                    let key = headers
                        .lines()
                        .find_map(|s| s.strip_prefix("idempotency-key: "))
                        .unwrap();
                    let key = Uuid::parse_str(key)?;
                    if path == "/capture" {
                        if let Some(expected) = expected_capture_key.take() {
                            assert_eq!(key, expected);
                        } else {
                            assert_eq!(key.get_version_num(), 4);
                            assert_ne!(key, supplied);
                        }
                    }
                }
                let body = r#"{"error":{"code":"revision_conflict","message":"stale revision"}}"#;
                write!(
                    stream,
                    "HTTP/1.1 409 Conflict\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        for (method, path, rev) in [
            ("POST", "/memories", None),
            ("POST", "/maintenance/merge", None),
            ("POST", "/admin/maintenance/run", None),
            ("POST", "/admin/maintenance/test", None),
            ("PATCH", "/memories/mem_1", Some(5)),
        ] {
            let error = client.request(method, path, None, rev).await.unwrap_err();
            assert_eq!(error.downcast::<ApiError>()?.code, "revision_conflict");
        }
        for key in [Some(supplied), None] {
            let error = client
                .send::<Value, _>(
                    "POST",
                    "/capture",
                    Some(&serde_json::json!({"memories":[]})),
                    None,
                    key,
                )
                .await
                .unwrap_err();
            assert_eq!(error.downcast::<ApiError>()?.code, "revision_conflict");
        }
        worker.join().unwrap()
    }
}
