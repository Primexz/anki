//! Additive, scope-aware batches. The caller holds BEGIN IMMEDIATE through
//! project resolution, duplicate checks, canonical saves and receipt storage.
use super::*;
use anki_domain::{Importance, Kind, Reference, validate_capture, validate_capture_metadata};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Batch {
    project_id: Option<String>,
    project_name: Option<String>,
    memories: Vec<Entry>,
    #[serde(default)]
    focus_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(deserialize_with = "capture_kind")]
    kind: Kind,
    title: String,
    content: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    references: Vec<Reference>,
    #[serde(default = "normal_importance")]
    importance: Importance,
}

fn normal_importance() -> Importance {
    Importance::Normal
}

fn capture_kind<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Kind, D::Error> {
    use serde::de::IntoDeserializer;
    let kind = String::deserialize(d)?;
    if kind == "fix" {
        return Ok(Kind::Lesson);
    }
    Kind::deserialize(kind.into_deserializer())
}

// Serde accepts positional structs, explicit null Options and externally
// tagged unit enums. None are part of the capture wire format.
fn capture_object(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|fields| !fields.values().any(Value::is_null))
}

fn entry_shape(entry: &Value) -> bool {
    capture_object(entry)
        && entry.get("importance").is_none_or(Value::is_string)
        && entry.get("references").is_none_or(|refs| {
            refs.as_array()
                .is_some_and(|items| items.iter().all(capture_object))
        })
}

/// Reject repeated names (including nested scope or kind overrides) before
/// Value would collapse them. Keep the original JSON shape for the service's
/// object, null and idempotency checks. The HTTP layer caps the batch size.
pub fn parse_capture_json(body: &[u8]) -> Result<Value> {
    let malformed = |_| invalid("Invalid capture request");
    serde_json::from_slice::<Batch>(body).map_err(malformed)?;
    serde_json::from_slice(body).map_err(malformed)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    saved: usize,
    duplicates: usize,
    ids: Vec<String>,
    project_id: Option<String>,
}

async fn resolve_project(db: &mut Db, actor: &str, batch: &Batch) -> Result<Option<String>> {
    let needed = batch
        .memories
        .iter()
        .any(|entry| entry.kind != Kind::Preference);
    match (needed, &batch.project_id, &batch.project_name) {
        (false, None, None) => Ok(None),
        (_, Some(id), None) if needed || !batch.focus_ids.is_empty() => {
            if !valid_id(id) {
                return Err(invalid("Invalid project ID"));
            }
            read::project_exists(db, id).await?;
            Ok(Some(id.clone()))
        }
        (false, None, Some(name)) if !batch.focus_ids.is_empty() => {
            // Hints may narrow scope but can never create a project.
            Ok(Some(
                read::project_by_name(&mut *db, name)
                    .await?
                    .ok_or_else(missing)?,
            ))
        }
        (true, None, Some(name)) => Ok(Some(match read::project_by_name(&mut *db, name).await? {
            Some(id) => id,
            None => create_project(db, actor, name).await?,
        })),
        (true, _, _) => Err(invalid(
            "Provide exactly one project ID or repository basename",
        )),
        (false, _, _) => Err(invalid("Omit project fields for shared or empty batches")),
    }
}

// Keep each branch on its partial index. An unrelated actor or a new key
// must not bring back discarded content.
const DUPLICATE: &str = "SELECT EXISTS(
            SELECT 1 FROM memories
            WHERE project_id IS ?1 AND status='active' AND content_fingerprint=?2
            UNION ALL
            SELECT 1 FROM memories
            WHERE project_id IS ?1 AND status IN ('archived','superseded') AND content_fingerprint=?2
        )";

async fn duplicate(db: &mut Db, scope: Option<&str>, content: &str) -> Result<bool> {
    let (_, fingerprint) = review::fingerprint(content);
    Ok(sqlx::query_scalar(DUPLICATE)
        .bind(scope)
        .bind(fingerprint)
        .fetch_one(db)
        .await?)
}

pub(super) fn parse(input: Value) -> Result<Batch> {
    if !capture_object(&input)
        || !input["memories"]
            .as_array()
            .is_some_and(|items| items.len() <= 4 && items.iter().all(entry_shape))
    {
        return Err(invalid(
            "Expected up to four memory objects and no null fields",
        ));
    }
    decode(input)
}

pub(super) async fn save(db: &mut Db, actor: &str, batch: Batch) -> Result<Receipt> {
    if batch.focus_ids.len() > 8 || batch.focus_ids.iter().any(|id| !valid_id(id)) {
        return Err(invalid("Expected at most eight memory IDs"));
    }
    // Validate the entire batch, including duplicates, before resolving a
    // project or doing any work on the canonical and derived tables.
    for entry in &batch.memories {
        validate_capture(&entry.title, &entry.content)?;
        if entry.kind == Kind::Preference && !entry.references.is_empty() {
            return Err(invalid(
                "Shared preferences cannot include repository references",
            ));
        }
        validate_capture_metadata(&entry.tags, &entry.references, entry.importance)?;
    }
    let project_id = resolve_project(db, actor, &batch).await?;
    let count = batch.memories.len();
    let mut ids = Vec::new();
    for mut entry in batch.memories {
        let scope = if entry.kind == Kind::Preference {
            None
        } else {
            project_id.as_deref()
        };
        let title = entry.title.trim();
        let content = entry.content.trim();
        if duplicate(db, scope, content).await? {
            continue;
        }
        entry.tags.push("auto-capture".into());
        let created = memory::insert(
            db,
            actor,
            memory::Fields {
                title: Some(title.to_owned()),
                content: Some(content.to_owned()),
                kind: Some(entry.kind),
                project_id: scope.map(str::to_owned),
                tags: Some(entry.tags),
                references: Some(entry.references),
                importance: Some(entry.importance),
                ..Default::default()
            },
        )
        .await?;
        ids.push(created.id);
    }
    if !batch.focus_ids.is_empty() {
        // Only existing eligible IDs. Without a project write each hint
        // retains its own scope. The assembler joins groups within one scope.
        // Store no caller-provided IDs in the receipt or the group token.
        // A new fact joins every pending peer of each group it touches.
        // Freeze membership before changing tokens. Each ticket has only
        // one group, so one indexed expansion suffices even after overlaps.
        // Focus-only requests leave outstanding groups and retries intact.
        sqlx::query(
            "WITH captured AS MATERIALIZED (
                SELECT DISTINCT m.project_id FROM json_each(?3) i
                CROSS JOIN memories m ON m.id=i.value
             ), direct AS MATERIALIZED (
                SELECT j.memory_id,j.project_id,j.hint_group,j.due_at,j.reviewed_at,
                       EXISTS(SELECT 1 FROM captured c WHERE c.project_id IS j.project_id) AS paired
                FROM (SELECT value FROM json_each(?2) UNION ALL SELECT value FROM json_each(?3)) i
                CROSS JOIN background_jobs j ON j.memory_id=i.value
                WHERE ?4 IS NULL OR j.project_id IS NULL OR j.project_id=?4
             ), touched AS MATERIALIZED (
                SELECT DISTINCT hint_group,project_id FROM direct
                WHERE paired AND hint_group IS NOT NULL AND due_at IS NOT NULL
             ), members AS MATERIALIZED (
                SELECT memory_id,project_id,due_at,paired FROM direct
                WHERE paired OR (hint_group IS NULL AND (due_at IS NOT NULL OR reviewed_at<=unixepoch()-?5))
                UNION ALL
                SELECT p.memory_id,p.project_id,p.due_at,1 FROM touched t
                CROSS JOIN background_jobs p INDEXED BY background_hints ON p.hint_group=t.hint_group
                WHERE p.project_id IS t.project_id AND p.due_at IS NOT NULL
             ), deadlines AS MATERIALIZED (
                SELECT project_id,max(unixepoch()+30,coalesce(max(due_at),0)) AS ready
                FROM members WHERE paired GROUP BY project_id
             )
             UPDATE background_jobs SET hint_group=?1,fresh=2,
                pending_at=coalesce(pending_at,unixepoch()),
                due_at=coalesce((SELECT ready FROM deadlines d
                    WHERE d.project_id IS background_jobs.project_id),due_at,unixepoch()+30)
             WHERE memory_id IN (SELECT memory_id FROM members)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(Json(&batch.focus_ids))
        .bind(Json(&ids))
        .bind(&project_id)
        .bind(automation::DAY)
        .execute(&mut *db)
        .await?;
    }
    Ok(Receipt {
        saved: ids.len(),
        duplicates: count - ids.len(),
        ids,
        project_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    #[test]
    fn duplicate_json_keys_cannot_override_scope_or_kind() {
        for body in [
            r#"{"project_name":"a","project_name":"b","memories":[]}"#,
            r#"{"memories":[{"kind":"fix","kind":"preference","title":"T","content":"C"}]}"#,
            r#"{"memories":[{"kind":"fact","title":"T","content":"C","tags":[],"tags":[]}]}"#,
            r#"{"memories":[{"kind":"note","title":"T","content":"C","references":[{"path":"a","path":"b"}]}]}"#,
        ] {
            assert!(parse_capture_json(body.as_bytes()).is_err());
        }
    }

    #[tokio::test]
    async fn all_kinds_round_trip_with_scoped_metadata_and_replay() {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await.unwrap();
        let kinds = [
            "fact",
            "preference",
            "decision",
            "constraint",
            "procedure",
            "note",
            "lesson",
            "fix",
        ];
        for batch in kinds.chunks(4) {
            let entries: Vec<_> = batch.iter().map(|&kind| {
                let mut entry = json!({
                    "kind":kind, "title":" Title ", "content":format!(" Save {kind}. "),
                    "tags":["#Rust","a","b","c","d","e","f","g"], "importance":"high"
                });
                if kind != "preference" {
                    entry["references"] = json!([{
                        "path":r"src\lib.rs", "symbol":" run ", "branch":"main", "commit":"abc", "hash":"123"
                    }]);
                }
                entry
            }).collect();
            let body = json!({"project_name":"Repo","memories":entries});
            let mut input = parse_capture_json(&serde_json::to_vec(&body).unwrap()).unwrap();
            input["idempotency_key"] = json!(Uuid::now_v7().to_string());
            let receipt = service
                .execute("agent:a", "capture", input.clone())
                .await
                .unwrap();
            assert_eq!(receipt["saved"], 4);
            assert_eq!(
                service
                    .execute("agent:a", "capture", input.clone())
                    .await
                    .unwrap(),
                receipt
            );
            input["memories"][0]["importance"] = json!("normal");
            assert_eq!(
                service
                    .execute("agent:a", "capture", input)
                    .await
                    .unwrap_err()
                    .status,
                409
            );
            for (i, &kind) in batch.iter().enumerate() {
                let record = service
                    .execute("owner", "memories.get", json!({"id":receipt["ids"][i]}))
                    .await
                    .unwrap();
                assert_eq!(record["kind"], if kind == "fix" { "lesson" } else { kind });
                assert_eq!(record["title"], "Title");
                assert_eq!(record["content"], format!("Save {kind}."));
                assert_eq!(record["importance"], "high");
                assert_eq!(
                    record["tags"],
                    json!(["a", "auto-capture", "b", "c", "d", "e", "f", "g", "rust"])
                );
                if kind == "preference" {
                    assert!(record["project_id"].is_null());
                    assert_eq!(record["references"], json!([]));
                } else {
                    assert_eq!(record["project_id"], receipt["project_id"]);
                    assert_eq!(
                        record["references"],
                        json!([{"path":"src/lib.rs","symbol":"run","branch":"main","commit":"abc","hash":"123"}])
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn preference_references_rejected_before_project_lookup_or_deduplication() {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await.unwrap();
        let mut preference = json!({
            "kind":"preference","title":"Style","content":"Use short paragraphs.","references":[]
        });
        let capture = |mut body: Value| {
            body["idempotency_key"] = json!(Uuid::now_v7().to_string());
            service.execute("agent:a", "capture", body)
        };
        let receipt = capture(json!({"memories":[preference]})).await.unwrap();
        assert_eq!(receipt["saved"], 1);
        preference["references"] = json!([{"path":"private/module.rs","symbol":"run"}]);
        for body in [
            json!({"memories":[preference]}),
            json!({"project_id":"missing","memories":[
                {"kind":"fact","title":"Build","content":"Use Cargo."}, preference
            ]}),
        ] {
            let error = capture(body).await.unwrap_err();
            assert_eq!(error.status, 400);
            assert!(!error.message.contains("private"));
        }
    }

    #[tokio::test]
    async fn rejects_invalid_metadata_even_on_duplicates_before_any_writes() {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await.unwrap();
        let entry = json!({"kind":"fact","title":"Build","content":"Use Cargo."});
        let mut input = json!({"project_name":"Repo","idempotency_key":Uuid::now_v7().to_string(),
            "memories":[entry,entry]});
        for changes in [
            json!({"kind":"unknown"}),
            json!({"kind":{"note":null}}),
            json!({"importance":"pinned"}),
            json!({"importance":null}),
            json!({"importance":{"normal":null}}),
            json!({"tags":null}),
            json!({"tags":[1]}),
            json!({"tags":vec!["a";9]}),
            json!({"references":null}),
            json!({"references":vec![json!({"path":"x"});5]}),
            json!({"references":[["x","s","b","c","h"]]}),
            json!({"references":[{"path":"x","branch":null}]}),
            json!({"references":[{"path":"x","project_id":"other"}]}),
            json!({"references":[{"path":"../x"}]}),
        ] {
            let mut bad = entry.clone();
            bad.as_object_mut()
                .unwrap()
                .extend(changes.as_object().unwrap().clone());
            input["memories"][1] = bad;
            let error = service
                .execute("agent:a", "capture", input.clone())
                .await
                .unwrap_err();
            assert_eq!(error.status, 400, "{changes}");
        }
        let secret = "glpat-0123456789abcdef";
        for field in ["tags", "path", "symbol", "branch", "commit", "hash"] {
            let mut bad = entry.clone();
            if field == "tags" {
                bad["tags"] = json!([secret]);
            } else {
                bad["references"] = json!([{"path":"src/lib.rs"}]);
                bad["references"][0][field] = json!(secret);
            }
            input["memories"][1] = bad;
            let error = service
                .execute("agent:a", "capture", input.clone())
                .await
                .unwrap_err();
            assert_eq!(error.code, "secret_detected");
            assert!(!error.message.contains(secret));
        }
        let counts: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM projects), (SELECT count(*) FROM memories),
                    (SELECT count(*) FROM idempotency)",
        )
        .fetch_one(service.pool())
        .await
        .unwrap();
        assert_eq!(counts, (0, 0, 0));
        input["memories"][1] = entry;
        input["memories"][1]["importance"] = json!("normal");
        let receipt = service.execute("agent:a", "capture", input).await.unwrap();
        assert_eq!(receipt["saved"], 1);
        assert_eq!(receipt["duplicates"], 1);
    }

    #[tokio::test]
    async fn superseded_content_stays_inactive_only_in_its_original_scope() {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await.unwrap();
        let capture = |project: &str, memories: Value| {
            service.execute(
                "agent:a",
                "capture",
                json!({
                    "project_name":project,"memories":memories,"idempotency_key":Uuid::now_v7().to_string()
                }),
            )
        };
        let receipt = capture(
            "Repo",
            json!([
                {"kind":"procedure","title":"Old","content":"Use make."},
                {"kind":"decision","title":"New","content":"Use cargo."}
            ]),
        )
        .await
        .unwrap();
        let old = &receipt["ids"][0];
        service
            .execute(
                "owner",
                "relations.create",
                json!({
                    "source":receipt["ids"][1],"target":old,"relation":"supersedes",
                    "source_revision":1,"target_revision":1
                }),
            )
            .await
            .unwrap();
        let retry = json!([{"kind":"note","title":"Build","content":"USE  make.","tags":["new"]}]);
        let same = capture("Repo", retry.clone()).await.unwrap();
        assert_eq!(same["duplicates"], 1);
        assert_eq!(same["ids"], json!([]));
        assert_eq!(capture("Other", retry).await.unwrap()["saved"], 1);
        let record = service
            .execute("owner", "memories.get", json!({"id":old}))
            .await
            .unwrap();
        assert_eq!(record["status"], "superseded");
        assert_eq!(record["tags"], json!(["auto-capture"]));
        assert_eq!(record["importance"], "normal");
    }

    #[tokio::test]
    async fn both_scopes_probe_active_and_inactive_fingerprint_indexes() {
        let home = tempfile::tempdir().unwrap();
        let service = Service::open(home.path().join("anki.db")).await.unwrap();
        for scope in [None, Some("project")] {
            let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
            let plan = query
                .push(DUPLICATE)
                .build()
                .bind(scope)
                .bind(vec![0u8; 32])
                .fetch_all(service.pool())
                .await
                .unwrap()
                .iter()
                .map(|r| r.get::<String, _>("detail"))
                .collect::<Vec<_>>()
                .join("\n");
            for index in ["review_fingerprints", "capture_inactive_fingerprints"] {
                assert!(
                    plan.contains(&format!(
                        "INDEX {index} (project_id=? AND content_fingerprint=?)"
                    )),
                    "{plan}"
                );
            }
        }
    }

    #[tokio::test]
    async fn concurrent_writers_share_scope_and_preserve_manual_memories() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("anki.db");
        let a = Service::open(path.clone()).await.unwrap();
        let b = Service::open(path).await.unwrap();
        let key = Uuid::now_v7().to_string();
        let batch = |name: &str| {
            json!({"project_name":name, "idempotency_key":key,
            "memories":[{"kind":"decision","title":"API","content":"Use HTTP."}]})
        };
        let (one, two) = tokio::join!(
            a.execute("agent:a", "capture", batch("Example")),
            b.execute("agent:b", "capture", batch("EXAMPLE"))
        );
        let (one, two) = (one.unwrap(), two.unwrap());
        assert_eq!(one["project_id"], two["project_id"]);
        assert_ne!(one["saved"], two["saved"]);
        assert_eq!(one["saved"], two["duplicates"]);
        assert_eq!(one["duplicates"], two["saved"]);

        let p = &one["project_id"];
        let manual = a.execute("owner", "memories.create", json!({
            "project_id":p, "title":"Manual", "content":"A != B", "idempotency_key":Uuid::now_v7().to_string()
        })).await.unwrap();
        let result = b
            .execute(
                "agent:b",
                "capture",
                json!({
                    "project_id":p, "idempotency_key":Uuid::now_v7().to_string(),
                    "memories":[
                        {"kind":"fix","title":"Same","content":"a  !=\n B"},
                        {"kind":"decision","title":"Different","content":"A == B"},
                        {"kind":"preference","title":"Shared","content":"A != B"}
                    ]
                }),
            )
            .await
            .unwrap();
        assert_eq!(result["saved"], 2);
        assert_eq!(result["duplicates"], 1);
        assert_eq!(
            a.execute("owner", "memories.get", json!({"id":manual["id"]}))
                .await
                .unwrap(),
            manual
        );
        let other = a
            .execute("agent:c", "capture", batch("Other"))
            .await
            .unwrap();
        assert_ne!(other["project_id"], *p);
        assert_eq!(other["saved"], 1);
    }

    #[tokio::test]
    async fn replay_survives_restart_archive_and_purge_without_text() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("anki.db");
        let service = Service::open(path.clone()).await.unwrap();
        let input = json!({"idempotency_key":Uuid::now_v7().to_string(),
            "memories":[{"kind":"preference","title":"Format","content":"Use short paragraphs."}]});
        let receipt = service
            .execute("agent:a", "capture", input.clone())
            .await
            .unwrap();
        let id = &receipt["ids"][0];
        let cached: String = sqlx::query_scalar("SELECT resource_id FROM idempotency")
            .fetch_one(service.pool())
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&cached).unwrap(),
            json!({"saved":1,"duplicates":0,"ids":[id],"project_id":null})
        );
        service
            .execute(
                "owner",
                "memories.archive",
                json!({"id":id,"expected_revision":1}),
            )
            .await
            .unwrap();
        service.pool().close().await;
        let service = Service::open(path).await.unwrap();
        assert_eq!(
            receipt,
            service
                .execute("agent:a", "capture", input.clone())
                .await
                .unwrap()
        );
        let mut fresh = input.clone();
        fresh["idempotency_key"] = json!(Uuid::now_v7().to_string());
        assert_eq!(
            service.execute("agent:b", "capture", fresh).await.unwrap()["duplicates"],
            1
        );
        assert_eq!(
            service
                .execute("owner", "memories.get", json!({"id":id}))
                .await
                .unwrap()["status"],
            "archived"
        );
        service
            .execute(
                "owner",
                "memories.purge",
                json!({"id":id,"expected_revision":2}),
            )
            .await
            .unwrap();
        assert_eq!(
            receipt,
            service.execute("agent:a", "capture", input).await.unwrap()
        );
        for sql in [
            "SELECT count(*) FROM memories",
            "SELECT count(*) FROM memory_revisions",
            "SELECT count(*) FROM search_sections",
            "SELECT count(*) FROM embedding_jobs",
            "SELECT count(*) FROM activity WHERE details LIKE '%paragraphs%'",
            "SELECT count(*) FROM idempotency WHERE resource_id LIKE '%paragraphs%'",
        ] {
            assert_eq!(
                sqlx::query_scalar::<_, i64>(sql)
                    .fetch_one(service.pool())
                    .await
                    .unwrap(),
                0
            );
        }
    }
}
