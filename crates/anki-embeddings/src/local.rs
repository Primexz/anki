use super::*;
use fastembed::{
    AutoDevicePolicy, InitOptionsUserDefined, Pooling, TextEmbedding, TokenizerFiles,
    UserDefinedEmbeddingModel,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

pub(crate) static ADMIN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
// Hash every file, including tokenizer configuration, before installation and
// again on load. The final session receives exactly the bytes that were checked.
const ARTIFACTS: [(usize, &str); 5] = [
    (
        133093490,
        "828e1496d7fabb79cfa4dcd84fa38625c0d3d21da474a00f08db0f559940cf35",
    ),
    (
        743,
        "094f8e891b932f2000c92cfc663bac4c62069f5d8af5b5278c4306aef3084750",
    ),
    (
        125,
        "b6d346be366a7d1d48332dbc9fdf3bf8960b5d879522b7799ddba59e76237ee3",
    ),
    (
        711396,
        "d241a60d5e8f04cc1b2b3e9ef7a4921b27bf526d9f6050ab90f9267a1f9e5c66",
    ),
    (
        366,
        "9261e7d79b44c8195c1cada2b453e55b00aeb81e907a6664974b4d7776172ab3",
    ),
];

fn check(i: usize, size: usize, hash: Sha256) -> Result<()> {
    ensure!(
        size == ARTIFACTS[i].0 && format!("{:x}", hash.finalize()) == ARTIFACTS[i].1,
        "embedding artifact verification failed: {}",
        FILES[i]
    );
    Ok(())
}

pub(crate) async fn install(home: &Path) -> Result<()> {
    let dir = directory(home);
    std::fs::create_dir_all(&dir)?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .timeout(Duration::from_secs(300))
        .build()?;
    let staging = tempfile::tempdir_in(&dir)?;
    for (i, name) in FILES.iter().enumerate() {
        let path = if i == 0 { "onnx/model.onnx" } else { name };
        let url = format!(
            "https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/5c38ec7c405ec4b44b94cc5a9bb96e735b38267a/{path}"
        );
        let mut response = client.get(url).send().await?.error_for_status()?;
        let mut file = std::fs::File::create_new(staging.path().join(name))?;
        let mut hash = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await? {
            size += chunk.len();
            ensure!(size <= ARTIFACTS[i].0, "oversize model file");
            hash.update(&chunk);
            file.write_all(&chunk)?;
        }
        check(i, size, hash)?;
        file.sync_all()?;
    }
    for name in FILES {
        std::fs::rename(staging.path().join(name), dir.join(name))?;
    }
    Ok(())
}

fn read(home: &Path, i: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(directory(home).join(FILES[i]))?
        .take(ARTIFACTS[i].0 as u64 + 1)
        .read_to_end(&mut bytes)?;
    check(i, bytes.len(), Sha256::new().chain_update(&bytes))?;
    Ok(bytes)
}
pub(crate) async fn verify(home: &Path) -> Result<()> {
    let home = home.to_owned();
    tokio::task::spawn_blocking(move || {
        for i in 0..FILES.len() {
            read(&home, i)?;
        }
        Ok(())
    })
    .await?
}

fn load(home: &Path) -> Result<TextEmbedding> {
    let tokenizer = TokenizerFiles {
        config_file: read(home, 1)?,
        special_tokens_map_file: read(home, 2)?,
        tokenizer_file: read(home, 3)?,
        tokenizer_config_file: read(home, 4)?,
    };
    let model =
        UserDefinedEmbeddingModel::new(read(home, 0)?, tokenizer).with_pooling(Pooling::Cls);
    let options = InitOptionsUserDefined::new()
        .with_max_length(512)
        .with_intra_threads(2)
        .with_auto_device(AutoDevicePolicy::PreferCPU);
    Ok(TextEmbedding::try_new_from_user_defined(model, options)?)
}

struct Request {
    text: String,
    reply: oneshot::Sender<QueryVector>,
}
type Channels = HashMap<usize, mpsc::Sender<Request>>;
static CHANNELS: LazyLock<Mutex<Channels>> = LazyLock::new(Mutex::default);

pub(crate) fn start(pool: SqlitePool, home: PathBuf) {
    // Key by pool options identity. Holding the Arc prevents reuse until exit.
    let key = pool.connect_options();
    let id = Arc::as_ptr(&key) as usize;
    let (tx, rx) = mpsc::channel(4);
    let mut channels = CHANNELS.lock().unwrap();
    if channels.get(&id).is_some_and(|c| !c.is_closed()) {
        return;
    }
    channels.insert(id, tx);
    tokio::spawn(async move {
        run(pool, home, rx).await;
        CHANNELS.lock().unwrap().remove(&id);
        drop(key);
    });
}

pub(crate) async fn query(pool: &SqlitePool, text: &str) -> Option<QueryVector> {
    if text.trim().is_empty() {
        return None;
    }
    let id = Arc::as_ptr(&pool.connect_options()) as usize;
    let tx = CHANNELS.lock().ok()?.get(&id)?.clone();
    let (reply, rx) = oneshot::channel();
    tx.try_send(Request {
        text: format!("Represent this sentence for searching relevant passages: {text}"),
        reply,
    })
    .ok()?;
    timeout(Duration::from_secs(2), rx).await.ok()?.ok()
}

async fn enabled(pool: &SqlitePool) -> Option<i64> {
    sqlx::query_scalar("SELECT generation FROM embedding_config WHERE enabled=1 AND model=?")
        .bind(MODEL)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

// One session per worker. Never hold a SQLite connection during inference.
// A timed-out caller drops its receiver, without spawning another ONNX task.
async fn run(pool: SqlitePool, home: PathBuf, mut rx: mpsc::Receiver<Request>) {
    let mut session: Option<(i64, TextEmbedding)> = None;
    let mut delay = Duration::ZERO;
    while !pool.is_closed() {
        let request = tokio::select! {
            _=pool.close_event()=>break,
            r=rx.recv()=>match r {Some(r) if r.reply.is_closed()=>continue,Some(r)=>Some(r),None=>break},
            _=tokio::time::sleep(delay)=>None,
        };
        delay = Duration::from_secs(1);
        let Some(generation) = enabled(&pool).await else {
            session = None;
            continue;
        };
        let job = if request.is_none() {
            match queue::claim(&pool).await {
                Ok(Some(job)) if job.generation == generation => Some(job),
                _ => continue,
            }
        } else {
            None
        };
        let text = match (&request, &job) {
            (Some(q), _) => q.text.clone(),
            (_, Some(j)) => j.text.clone(),
            _ => continue,
        };
        let dir = home.clone();
        let previous = session.take().filter(|(g, _)| *g == generation);
        let result = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut model = match previous {
                Some((_, m)) => m,
                None => load(&dir)?,
            };
            let values = model
                .embed([text], Some(1))?
                .pop()
                .ok_or_else(|| anyhow::anyhow!("no embedding"))?;
            ensure!(
                values.len() == DIM && values.iter().all(|v| v.is_finite()),
                "invalid embedding"
            );
            Ok((model, values))
        })
        .await;
        if let Ok(Ok((model, values))) = result {
            session = Some((generation, model));
            if let Some(q) = request {
                let _ = q.reply.send(QueryVector { generation, values });
            } else if let Some(job) = job {
                let _ = queue::finish(&pool, &job, &values).await;
            }
            delay = Duration::from_millis(5);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_corrupt_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let model = directory(dir.path());
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join(FILES[1]), vec![0; ARTIFACTS[1].0]).unwrap();
        assert!(read(dir.path(), 1).is_err());
    }
}
