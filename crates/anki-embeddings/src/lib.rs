//! Optional local inference. Database state lives alongside the section index
//! even in lexical-only builds, so switching binaries doesn't lose invalidations.
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use sqlx::{SqliteConnection, SqlitePool};
use std::path::{Path, PathBuf};

#[cfg(feature = "semantic")]
mod local;
#[cfg(any(feature = "semantic", test))]
mod queue;

pub const DIM: usize = 384;
pub const MODEL: &str = "BAAI/bge-small-en-v1.5@5c38ec7c405ec4b44b94cc5a9bb96e735b38267a:cls-v1";
pub struct QueryVector {
    pub generation: i64,
    pub values: Vec<f32>,
}

pub async fn init(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::raw_sql(include_str!("schema.sql"))
        .execute(&mut *conn)
        .await?;
    sqlx::query("INSERT OR IGNORE INTO embedding_config VALUES(1,?,1,0)")
        .bind(MODEL)
        .execute(&mut *conn)
        .await?;
    let old: String = sqlx::query_scalar("SELECT model FROM embedding_config")
        .fetch_one(&mut *conn)
        .await?;
    if old != MODEL {
        reset(conn, false).await?;
    }
    Ok(())
}

pub async fn enqueue(conn: &mut SqliteConnection, id: &str) -> Result<()> {
    sqlx::query("INSERT OR IGNORE INTO embedding_jobs(section_id,revision,model,generation)
        SELECT s.section_id,s.revision,c.model,c.generation FROM search_sections s,embedding_config c
        WHERE c.enabled=1 AND c.model=? AND s.memory_id=?")
        .bind(MODEL).bind(id).execute(conn).await?;
    Ok(())
}

async fn reset(conn: &mut SqliteConnection, enabled: bool) -> Result<()> {
    sqlx::query("UPDATE embedding_config SET model=?,enabled=?,generation=generation+1")
        .bind(MODEL)
        .bind(enabled)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM embedding_jobs")
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM embedding_vectors")
        .execute(&mut *conn)
        .await?;
    if enabled {
        sqlx::query("INSERT INTO embedding_jobs(section_id,revision,model,generation)
            SELECT s.section_id,s.revision,c.model,c.generation FROM search_sections s,embedding_config c
            JOIN memories m ON m.id=s.memory_id AND m.revision=s.revision AND m.status='active'")
            .execute(conn).await?;
    }
    Ok(())
}

pub async fn embeddings(pool: &SqlitePool, home: &Path, action: &str) -> Result<Value> {
    #[cfg(feature = "semantic")]
    let _guard = local::ADMIN.lock().await;
    #[cfg(feature = "semantic")]
    if action == "install" {
        local::install(home).await?;
    }
    #[cfg(not(feature = "semantic"))]
    if matches!(action, "install" | "enable" | "rebuild") {
        bail!("build with the semantic feature to use local embeddings");
    }

    match action {
        "status" | "install" => {}
        "enable" | "rebuild" | "disable" | "remove" => {
            let enable = matches!(action, "enable" | "rebuild");
            #[cfg(feature = "semantic")]
            if enable {
                local::verify(home).await?;
            }
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            let active: bool = sqlx::query_scalar("SELECT enabled FROM embedding_config")
                .fetch_one(&mut *tx)
                .await?;
            ensure!(
                action != "rebuild" || active,
                "enable embeddings before rebuilding"
            );
            if action != "enable" || !active {
                reset(&mut tx, enable).await?;
            }
            tx.commit().await?;
            if action == "remove" {
                for name in FILES {
                    if let Err(e) = std::fs::remove_file(directory(home).join(name))
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(e.into());
                    }
                }
            }
        }
        _ => bail!("unknown embeddings action"),
    }
    let (enabled,generation,pending,vectors,retries):(bool,i64,i64,i64,i64)=sqlx::query_as(
        "SELECT enabled,generation,(SELECT count(*) FROM embedding_jobs),(SELECT count(*) FROM embedding_vectors),
        (SELECT count(*) FROM embedding_jobs WHERE attempts>1) FROM embedding_config")
        .fetch_one(pool).await?;
    let installed = FILES.iter().all(|f| directory(home).join(f).is_file());
    Ok(
        json!({"model":"BAAI/bge-small-en-v1.5","version":MODEL,"dimensions":DIM,"available":cfg!(feature="semantic"),
        "installed":installed,"enabled":enabled,"generation":generation,"pending":pending,"vectors":vectors,"retrying":retries}),
    )
}

const FILES: [&str; 5] = [
    "model.onnx",
    "config.json",
    "special_tokens_map.json",
    "tokenizer.json",
    "tokenizer_config.json",
];
fn directory(home: &Path) -> PathBuf {
    home.join("models").join("bge-small-en-v1.5")
}

pub fn start_workers(pool: SqlitePool, home: PathBuf) {
    #[cfg(feature = "semantic")]
    local::start(pool, home);
    #[cfg(not(feature = "semantic"))]
    let _ = (pool, home);
}

pub async fn query(pool: &SqlitePool, text: &str) -> Option<QueryVector> {
    #[cfg(feature = "semantic")]
    return local::query(pool, text).await;
    #[cfg(not(feature = "semantic"))]
    {
        let _ = (pool, text);
        None
    }
}

// Compute cosine rather than assuming stored data has unit norm.
pub fn cosine(query: &[f32], bytes: &[u8]) -> Option<f64> {
    if query.len() != DIM || bytes.len() != DIM * 4 {
        return None;
    }
    let (mut dot, mut a, mut b) = (0., 0., 0.);
    for (&x, y) in query.iter().zip(bytes.chunks_exact(4)) {
        let x = f64::from(x);
        let y = f64::from(f32::from_le_bytes(y.try_into().ok()?));
        dot += x * y;
        a += x * x;
        b += y * y;
    }
    let value = dot / (a * b).sqrt();
    value.is_finite().then_some(value.clamp(-1., 1.))
}
