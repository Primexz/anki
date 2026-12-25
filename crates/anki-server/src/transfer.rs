//! Portable transfer includes current content and links. Only SQLite snapshots
//! carry the original identities, merge receipts, audit log and full history.
use crate::error::{Error, Result};
use futures_util::TryStreamExt;
use sqlx::SqlitePool;

pub const ARCHIVE_LIMIT: usize = 64 * 1024 * 1024;

// Count exactly the UTF-8 bytes that will be written, including the separators
// between rows. Share each projection between measurement and serialization.
macro_rules! part {
    ($prefix:literal,$json:literal,$from:literal,$order:literal) => {
        (
            $prefix,
            concat!(
                "SELECT coalesce(sum(octet_length(",
                $json,
                ")+1),1)-1 FROM ",
                $from
            ),
            concat!("SELECT ", $json, " FROM ", $from, " ORDER BY ", $order),
        )
    };
}
const PARTS: [(&str, &str, &str); 3] = [
    part!(
        r#"{"version":"1.0","projects":["#,
        "json_object('id',id,'name',name)",
        "projects",
        "id"
    ),
    part!(
        r#"],"memories":["#,
        "r.snapshot",
        "memories m JOIN memory_revisions r ON m.id=r.memory_id AND m.revision=r.revision",
        "m.id"
    ),
    part!(
        r#"],"relations":["#,
        "json_object('source',source,'target',target,'relation',relation)",
        "relations",
        "source,target,relation"
    ),
];

pub async fn export(pool: &SqlitePool, limit: usize) -> Result<Vec<u8>> {
    let mut tx = pool.begin().await?;
    let too_large = || Error::invalid("Use a SQLite backup for exports larger than 64 MiB");
    let mut size = 2usize; // final ]}
    for (prefix, measure, _) in PARTS {
        let bytes: i64 = sqlx::query_scalar(measure).fetch_one(&mut *tx).await?;
        let bytes = usize::try_from(bytes).map_err(|_| too_large())?;
        size = size
            .checked_add(prefix.len())
            .and_then(|n| n.checked_add(bytes))
            .filter(|n| *n <= limit)
            .ok_or_else(too_large)?;
    }
    // A single read transaction pins all rows between passes. Snapshot text
    // is already valid JSON. Stream it into the final buffer without cloning
    // any vectors of projects, memories or links.
    let mut output = Vec::with_capacity(size);
    for (prefix, _, select) in PARTS {
        output.extend_from_slice(prefix.as_bytes());
        let mut rows = sqlx::query_scalar::<_, String>(select).fetch(&mut *tx);
        let mut first = true;
        while let Some(row) = rows.try_next().await? {
            if !first {
                output.push(b',');
            }
            first = false;
            output.extend_from_slice(row.as_bytes());
        }
    }
    output.extend_from_slice(b"]}");
    if output.len() != size {
        return Err(Error::internal("export size mismatch"));
    }
    tx.commit().await?;
    Ok(output)
}
