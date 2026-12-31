mod api;
mod auth;
mod backup;
mod docs;
mod error;
mod maintenance;
mod settings;
mod transfer;
mod updates;
mod web;

use anki_application::Service;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
};
use tokio::sync::{Mutex, Semaphore};
use tracing_subscriber::EnvFilter;

pub use backup::restore;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    server: Server,
    backup: backup::Backup,
    maintenance: maintenance::Schedule,
    search: settings::Search,
}
#[derive(Deserialize)]
#[serde(default)]
struct Server {
    allowed_hosts: Vec<String>,
    check_for_updates: bool,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            check_for_updates: true,
        }
    }
}

impl Config {
    fn load(home: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = match options.read(true).open(home.join("config.toml")) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context("open config.toml as a regular file without symlinks"),
        };
        let meta = file.metadata()?;
        ensure!(meta.is_file(), "config.toml must be a regular file");
        let mut raw = String::new();
        file.read_to_string(&mut raw)?;
        // TOML diagnostics can include the source line and its credentials.
        let config: Self =
            toml::from_str(&raw).map_err(|_| anyhow::anyhow!("invalid config.toml"))?;
        #[cfg(unix)]
        if config.maintenance.has_api_key() {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                meta.nlink() == 1 && matches!(meta.mode() & 0o7777, 0o400 | 0o600),
                "config.toml contains an API key. Remove hard links and run chmod 600 config.toml"
            );
        }
        config.maintenance.validate()?;
        Ok(config)
    }
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    ensure!(
        fs::symlink_metadata(path)?.is_dir(),
        "expected a private directory at {}",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            fs::metadata(path)?.permissions().mode() & 0o077 == 0,
            "unsafe directory permissions at {}. Use a dedicated private directory with mode 0700",
            path.display()
        );
    }
    Ok(())
}

fn private_file(path: &Path, exclusive: bool) -> Result<File> {
    if !exclusive && let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            meta.is_file(),
            "expected regular file at {}",
            path.display()
        );
    }
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .create_new(exclusive);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        ensure!(
            file.metadata()?.nlink() == 1,
            "unexpected hard link at {}",
            path.display()
        );
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    Ok(())
}

fn lock(home: &Path) -> Result<File> {
    ensure!(!home.as_os_str().is_empty(), "empty home path");
    private_dir(home)?;
    let file = private_file(&home.join("server.lock"), false)?;
    file.try_lock()
        .context("Anki home is in use, stop the server first")?;
    private_dir(&home.join("data"))?;
    private_dir(&home.join("backups"))?;
    Ok(file)
}

fn owner_token(home: &Path) -> Result<String> {
    let path = home.join("owner.token");
    if !path.try_exists()? {
        let mut file = private_file(&path, true)?;
        let token = auth::secret("owner");
        writeln!(file, "{token}")?;
        file.sync_all()?;
        sync_dir(home)?;
        Ok(token)
    } else {
        private_file(&path, false)?;
        let token = fs::read_to_string(path)?.trim().to_owned();
        ensure!(
            token.len() >= 32 && token.bytes().all(|c| c.is_ascii_graphic()),
            "invalid owner.token"
        );
        Ok(token)
    }
}

type App = Arc<ServerState>;
struct ServerState {
    service: Service,
    home: PathBuf,
    auth: auth::Auth,
    config: Config,
    updates: updates::ReleaseCache,
    maintenance: maintenance::Worker,
    settings: tokio::sync::watch::Sender<settings::Settings>,
    slots: Semaphore,
    requests: AtomicU64,
    errors: AtomicU64,
    backup_failures: AtomicU64,
    last_backup: AtomicU64,
    recall_tokens: AtomicU64,
    searches: AtomicU64,
    empty_searches: AtomicU64,
    search_us: AtomicU64,
    writes: AtomicU64,
    write_us: AtomicU64,
    latency_us: AtomicU64,
    reindexes: AtomicU64,
    transfer_lock: Mutex<()>,
    backup_lock: Mutex<()>,
}
async fn open(home: &Path, bind: SocketAddr) -> Result<App> {
    let config = Config::load(home)?;
    let settings = tokio::sync::watch::Sender::new(settings::load(home, &config)?);
    let token = owner_token(home)?;
    let path = home.join("data/anki.db");
    private_file(&path, false)?;
    backup::before_migrations(home, &path).await?;
    let service = Service::open(path).await?;
    let auth = auth::Auth::new(
        service.pool(),
        &token,
        bind,
        config.server.allowed_hosts.clone(),
    )
    .await?;
    Ok(Arc::new(ServerState {
        home: home.into(),
        service,
        auth,
        updates: updates::ReleaseCache::default(),
        maintenance: maintenance::Worker::new(&config.maintenance),
        config,
        settings,
        slots: Semaphore::new(64),
        requests: AtomicU64::default(),
        errors: AtomicU64::default(),
        backup_failures: AtomicU64::default(),
        last_backup: AtomicU64::new(backup::last_success(home)?),
        searches: AtomicU64::default(),
        empty_searches: AtomicU64::default(),
        search_us: AtomicU64::default(),
        writes: AtomicU64::default(),
        write_us: AtomicU64::default(),
        recall_tokens: AtomicU64::default(),
        latency_us: AtomicU64::default(),
        reindexes: AtomicU64::default(),
        transfer_lock: Mutex::new(()),
        backup_lock: Mutex::new(()),
    }))
}

/// Initialize credentials, storage and derived indexes without starting a listener.
pub async fn init(home: &Path) -> Result<()> {
    let _lock = lock(home)?;
    let app = open(home, "127.0.0.1:7391".parse()?).await?;
    app.service.pool().close().await;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _=term.recv()=>{},
                _=tokio::signal::ctrl_c()=>{},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Start the HTTP service. Hosted deployments should terminate TLS at a proxy
/// preserving Host and configure server.allowed_hosts with external authorities.
pub async fn serve(home: PathBuf, bind: SocketAddr) -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("anki_server=info")),
        )
        .try_init();
    let _lock = lock(&home)?;
    let app = open(&home, bind).await?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    if !bind.ip().is_loopback() {
        tracing::warn!("HTTP listener is exposed beyond loopback. Use a TLS reverse proxy");
    }
    tracing::info!(address=%listener.local_addr()?,"Anki ready");
    anki_retrieval::start_workers(app.service.pool().clone(), home);
    let (stop_backup, backup_rx) = tokio::sync::oneshot::channel();
    let (stop_maintenance, maintenance_rx) = tokio::sync::oneshot::channel();
    let backup = tokio::spawn(backup::periodic(app.clone(), backup_rx));
    let maintenance = tokio::spawn(maintenance::periodic(app.clone(), maintenance_rx));
    let result = axum::serve(listener, api::router(app.clone()))
        .with_graceful_shutdown(shutdown())
        .await;
    let _ = stop_maintenance.send(());
    let _ = stop_backup.send(());
    let (backup, maintenance) = tokio::join!(backup, maintenance);
    app.service.pool().close().await;
    backup?;
    maintenance?;
    result?;
    Ok(())
}

#[cfg(test)]
mod tests;
