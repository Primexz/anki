use crate::{App, error::Error, private_file};
use anki_application::CORE_VERSION;
use anki_domain::Memory;
use anyhow::{Context, Result, ensure};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(default)]
pub struct Backup {
    pub enabled: bool,
    pub interval_hours: u64,
    pub retention_days: u64,
    pub retention_weeks: u64,
}
impl Default for Backup {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_hours: 24,
            retention_days: 30,
            retention_weeks: 12,
        }
    }
}

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
async fn connect(path: &Path, read_only: bool) -> Result<SqliteConnection> {
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "expected a regular SQLite file"
    );
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(read_only)
        .immutable(read_only);
    Ok(SqliteConnection::connect_with(&options).await?)
}

async fn verify(path: &Path) -> Result<()> {
    ensure!(fs::metadata(path)?.len() > 0, "empty backup");
    let mut conn = connect(path, true).await?;
    let result: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await?;
    ensure!(result == "ok", "SQLite integrity check failed");
    ensure!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_optional(&mut conn)
            .await?
            .is_none(),
        "orphaned records in backup"
    );
    let current: i64 =
        sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success=1")
            .fetch_one(&mut conn)
            .await?;
    ensure!(
        (1..=CORE_VERSION).contains(&current),
        "unsupported schema version"
    );
    let failed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE success<>1 OR version<1 OR version>?)",
    )
    .bind(current)
    .fetch_one(&mut conn)
    .await?;
    ensure!(!failed, "invalid migration history");
    verify_history(&mut conn).await?;
    conn.close().await?;
    Ok(())
}

// A foreign key check cannot detect missing history or malformed JSON fields.
// Read the composite revision index in order and retain just one identity.
async fn verify_history(conn: &mut SqliteConnection) -> Result<()> {
    let mut rows = sqlx::query(
        r#"
        SELECT m.id, m.revision AS head, m.created_at, m.created_by,
               r.revision, r.snapshot,
               CASE WHEN r.revision=m.revision THEN json_object(
                   'id',m.id,'revision',m.revision,'project_id',m.project_id,
                   'title',m.title,'summary',m.summary,'content',m.content,'kind',m.kind,
                   'tags',json(m.tags),'references',json(m."references"),
                   'status',m.status,'importance',m.importance,
                   'created_by',m.created_by,'created_at',m.created_at,
                   'updated_by',m.updated_by,'updated_at',m.updated_at
               ) END AS canonical
        FROM memories m LEFT JOIN memory_revisions r ON r.memory_id=m.id
        ORDER BY m.id,r.revision"#,
    )
    .fetch(conn);
    let mut previous = String::new();
    let mut last_revision = 0;
    let mut head = 0;
    while let Some(row) = rows.try_next().await? {
        let id: &str = row.try_get("id")?;
        ensure!(!id.is_empty(), "empty memory identity");
        if id != previous {
            ensure!(last_revision == head, "missing current memory revision");
            previous = id.to_owned();
            head = row.try_get::<i64, _>("head")?;
            last_revision = 0;
        }
        let revision: i64 = row.try_get("revision")?;
        ensure!(
            revision <= head && revision.checked_sub(1) == Some(last_revision),
            "invalid revision sequence"
        );
        let raw: &str = row.try_get("snapshot")?;
        let memory: Memory =
            serde_json::from_str(raw).map_err(|_| anyhow::anyhow!("malformed memory revision"))?;
        ensure!(
            memory.id == id
                && memory.revision == revision
                && memory.created_at == row.try_get::<&str, _>("created_at")?
                && memory.created_by == row.try_get::<&str, _>("created_by")?,
            "inconsistent revision identity"
        );
        if revision == head {
            let canonical: Value = serde_json::from_str(row.try_get("canonical")?)?;
            ensure!(
                serde_json::to_value(&memory)? == canonical,
                "current revision differs from memory"
            );
        }
        last_revision = revision;
    }
    ensure!(last_revision == head, "missing current memory revision");
    Ok(())
}

// SQLite takes one consistent read transaction, including committed WAL pages.
async fn snapshot(conn: &mut SqliteConnection, home: &Path, kind: &str) -> Result<PathBuf> {
    let dir = home.join("backups");
    let name = format!(
        "anki-{kind}-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        Uuid::new_v4()
    );
    let tmp = Temp(dir.join(format!(".{name}.tmp")));
    let path = dir.join(format!("{name}.db"));
    private_file(&tmp.0, true)?;
    sqlx::query("VACUUM INTO ?")
        .bind(tmp.0.to_str().context("non-UTF8 backup path")?)
        .execute(conn)
        .await?;
    verify(&tmp.0).await?;
    fs::File::open(&tmp.0)?.sync_all()?;
    fs::rename(&tmp.0, &path)?;
    crate::sync_dir(&dir)?;
    Ok(path)
}

pub async fn before_migrations(home: &Path, path: &Path) -> Result<()> {
    if !path.try_exists()? || fs::metadata(path)?.len() == 0 {
        return Ok(());
    }
    let mut conn = connect(path, false).await?;
    let initialized: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='_sqlx_migrations')",
    )
    .fetch_one(&mut conn)
    .await?;
    if initialized {
        let current: Option<i64> =
            sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations WHERE success=1")
                .fetch_one(&mut conn)
                .await?;
        if let Some(current) = current {
            ensure!(
                current <= CORE_VERSION,
                "database schema is newer than this server"
            );
            if current < CORE_VERSION {
                snapshot(&mut conn, home, "migration")
                    .await
                    .context("pre-migration backup failed")?;
            }
        }
    } else {
        let tables: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE type='table'")
                .fetch_one(&mut conn)
                .await?;
        ensure!(tables == 0, "refusing to migrate an unknown database");
    }
    conn.close().await?;
    Ok(())
}

const STATE: &str = "backup-state.json";

#[derive(Default, Serialize, Deserialize)]
struct Completions {
    manual: Option<Completion>,
    auto: Option<Completion>,
}
#[derive(Serialize, Deserialize)]
struct Completion {
    filename: String,
    completed: u64,
    bytes: u64,
    modified: SystemTime,
}

impl Completion {
    // Metadata may invalidate a verified completion. It can never create one
    // or advance its timestamp. Restrict checks to the two recorded names.
    fn matches(&self, home: &Path, kind: &str) -> bool {
        let name = Path::new(&self.filename);
        if name.file_name() != Some(name.as_os_str()) || snapshot_kind(name) != Some(kind) {
            return false;
        }
        let Ok(meta) = fs::symlink_metadata(home.join("backups").join(name)) else {
            return false;
        };
        meta.is_file()
            && meta.len() == self.bytes
            && meta.modified().ok() == Some(self.modified)
            && self.completed
                <= SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
    }
}
impl Completions {
    fn load(home: &Path) -> Result<Self> {
        let file = home.join(STATE);
        match fs::symlink_metadata(&file) {
            Ok(meta) => ensure!(
                meta.is_file() && meta.len() <= 4096,
                "invalid backup state file"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        }
        let mut state: Self = serde_json::from_slice(&fs::read(file)?).unwrap_or_default();
        state.manual = state.manual.filter(|v| v.matches(home, "manual"));
        state.auto = state.auto.filter(|v| v.matches(home, "auto"));
        Ok(state)
    }
    fn latest(&self) -> u64 {
        self.manual
            .iter()
            .chain(&self.auto)
            .map(|v| v.completed)
            .max()
            .unwrap_or_default()
    }
    fn record(home: &Path, path: &Path, kind: &str) -> Result<u64> {
        let mut state = Self::load(home)?;
        let meta = fs::symlink_metadata(path)?;
        let completion = Completion {
            filename: path
                .file_name()
                .and_then(|v| v.to_str())
                .context("invalid snapshot name")?
                .to_owned(),
            completed: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            bytes: meta.len(),
            modified: meta.modified()?,
        };
        match kind {
            "manual" => state.manual = Some(completion),
            "auto" => state.auto = Some(completion),
            _ => anyhow::bail!("unknown backup kind"),
        }
        let file = tempfile::NamedTempFile::new_in(home)?;
        serde_json::to_writer(file.as_file(), &state)?;
        file.as_file().sync_all()?;
        file.persist(home.join(STATE))?;
        crate::sync_dir(home)?;
        Ok(state.latest())
    }
}

async fn create(app: &App, kind: &str) -> Result<PathBuf> {
    let result = async {
        let mut conn = app.service.pool().acquire().await?;
        let path = snapshot(&mut conn, &app.home, kind).await?;
        let completed = Completions::record(&app.home, &path, kind)?;
        app.last_backup.store(completed, Ordering::Relaxed);
        Ok(path)
    }
    .await;
    if result.is_err() {
        app.backup_failures.fetch_add(1, Ordering::Relaxed);
    }
    result
}

pub async fn admin(app: &App, input: &Value) -> crate::error::Result<Value> {
    let _guard = app.backup_lock.lock().await;
    let path = match input["action"].as_str() {
        Some("create") => create(app, "manual").await.map_err(Error::internal)?,
        Some("verify") => {
            let path = Path::new(
                input["path"]
                    .as_str()
                    .ok_or_else(|| Error::invalid("Expected backup path"))?,
            );
            let dir = app.home.join("backups");
            let path = if path.components().count() == 1 {
                dir.join(path)
            } else {
                path.to_path_buf()
            };
            if path.parent() != Some(&dir) || path.extension().is_none_or(|v| v != "db") {
                return Err(Error::invalid("Expected a file in the backup directory"));
            }
            verify(&path)
                .await
                .map_err(|_| Error::invalid("Backup verification failed"))?;
            path
        }
        _ => return Err(Error::invalid("Expected create or verify")),
    };
    Ok(json!({"path":path,"verified":true}))
}

fn snapshot_kind(path: &Path) -> Option<&str> {
    if path.extension()? != "db" {
        return None;
    }
    let name = path.file_stem()?.to_str()?.strip_prefix("anki-")?;
    for kind in ["auto", "manual", "before-restore", "migration"] {
        if let Some((stamp, id)) = name
            .strip_prefix(kind)
            .and_then(|v| v.strip_prefix('-'))
            .and_then(|v| v.split_once('-'))
            && stamp.parse::<u64>().is_ok()
            && Uuid::parse_str(id).is_ok()
        {
            return Some(kind);
        }
    }
    None
}

pub(super) fn last_success(home: &Path) -> Result<u64> {
    Ok(Completions::load(home)?.latest())
}

fn scheduled(home: &Path) -> Result<Vec<(Duration, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(home.join("backups"))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file() && snapshot_kind(&path) == Some("auto") {
            files.push((
                entry.metadata()?.modified()?.elapsed().unwrap_or_default(),
                path,
            ));
        }
    }
    Ok(files)
}
pub(super) async fn automatic(app: &App) -> Result<()> {
    let _guard = app.backup_lock.lock().await;
    let config = *app.settings.borrow();
    if !config.backup_enabled {
        return Ok(());
    }
    let state = Completions::load(&app.home)?;
    app.last_backup.store(state.latest(), Ordering::Relaxed);
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    if state
        .auto
        .is_some_and(|auto| now.saturating_sub(auto.completed) < config.interval_hours * 3600)
    {
        return Ok(());
    }
    let mut files = scheduled(&app.home)?;
    create(app, "auto").await?;
    // Keep the newest snapshot in each UTC week past daily retention.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    files.sort_unstable();
    let mut kept = std::collections::HashSet::new();
    for (age, path) in files {
        let week = now.saturating_sub(age).as_secs() / 604800;
        let weekly = age.as_secs() < config.retention_weeks * 604800 && kept.insert(week);
        if !weekly && age.as_secs() >= config.retention_days * 86400 {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}
pub async fn periodic(app: App, mut stop: tokio::sync::oneshot::Receiver<()>) {
    let mut settings = app.settings.subscribe();
    loop {
        if let Err(e) = automatic(&app).await {
            tracing::error!(error=%e,"automatic backup failed");
        }
        tokio::select! {
            _=tokio::time::sleep(Duration::from_secs(60))=>{},
            _=settings.changed()=>{},
            _=&mut stop=>break,
        }
    }
}

pub async fn restore(home: &Path, source: &Path) -> Result<()> {
    let _lock = crate::lock(home)?;
    let dir = home.join("data");
    let db = dir.join("anki.db");
    ensure!(
        fs::symlink_metadata(source)?.is_file(),
        "expected a regular backup file"
    );
    ensure!(
        !db.try_exists()? || db.canonicalize()? != source.canonicalize()?,
        "cannot restore from the live database"
    );
    for suffix in ["-wal", "-journal"] {
        let mut sidecar = source.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Ok(meta) => ensure!(
                meta.is_file() && meta.len() == 0,
                "expected a self-contained snapshot without a journal"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let staged = Temp(dir.join(format!(".restore-{}.db", Uuid::new_v4())));
    let mut output = private_file(&staged.0, true)?;
    std::io::copy(&mut fs::File::open(source)?, &mut output)?;
    output.sync_all()?;
    drop(output);
    verify(&staged.0).await.context("invalid Anki snapshot")?;
    // Validate the actual application schema and migration checksums before
    // touching the live DB. The source remains an unchanged recovery point.
    let probe = anki_application::Service::open(staged.0.clone())
        .await
        .context("incompatible Anki snapshot")?;
    // Home configuration survives restore. Require an explicit owner resume
    // before sharing anything from the restored vault with that provider.
    probe.maintenance_control("pause").await?;
    probe.pool().close().await;
    // Never resurrect a revoked token by restoring an earlier database.
    let mut copy = connect(&staged.0, false).await?;
    sqlx::query("DROP TABLE IF EXISTS server_credentials")
        .execute(&mut copy)
        .await?;
    if db.try_exists()? {
        let mut live = connect(&db, false)
            .await
            .context("cannot open live database for recovery")?;
        checkpoint(&mut live).await?;
        // A separate snapshot is durable before the live name changes. Never
        // move a WAL out from under its DB, even when replacement fails.
        snapshot(&mut live, home, "before-restore")
            .await
            .context("could not secure the live rollback snapshot")?;
        crate::maintenance::preserve_usage(&mut live, &mut copy).await?;
        live.close().await?;
        fs::File::open(&db)?.sync_all()?;
    }
    checkpoint(&mut copy).await?;
    copy.close().await?;
    verify(&staged.0).await?;
    fs::File::open(&staged.0)?.sync_all()?;
    // A nonempty journal could belong to the old DB or to a missing DB.
    // Leave it untouched, so it can be recovered with the original main file.
    for suffix in ["-wal", "-journal", "-shm"] {
        let sidecar = dir.join(format!("anki.db{suffix}"));
        match fs::symlink_metadata(&sidecar) {
            Ok(meta) => {
                ensure!(
                    meta.is_file() && meta.len() == 0,
                    "unexpected live SQLite sidecar, restore aborted"
                );
                fs::remove_file(sidecar)?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    crate::sync_dir(&dir)?;
    fs::rename(&staged.0, &db)?;
    crate::sync_dir(&dir)?;
    Ok(())
}

async fn checkpoint(conn: &mut SqliteConnection) -> Result<()> {
    let (busy, log, done): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)")
        .fetch_one(conn)
        .await?;
    ensure!(
        busy == 0 && log == done && matches!(log, 0 | -1),
        "live WAL checkpoint was incomplete, restore aborted"
    );
    Ok(())
}
