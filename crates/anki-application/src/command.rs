use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    name: String,
}

enum Command {
    Project(Project),
    RenameProject(projects::Rename),
    DeleteProject(projects::Delete),
    Create(memory::Fields),
    Edit(Box<memory::Edit>),
    Link(graph::LinkAction, graph::Change),
    Capture(capture::Batch),
    Merge(maintenance::Merge),
    Undo(ById),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Outcome {
    Project { id: String, name: String },
    DeletedProject(projects::Deleted),
    Created(Memory),
    Edited(memory::Edited),
    Link(graph::Edge),
    Capture(capture::Receipt),
    Merge(maintenance::MergeResult),
    Undo(maintenance::Undone),
}

impl Command {
    async fn parse(db: &mut Db, kind: Mutation, input: Value) -> Result<Self> {
        Ok(match kind {
            Mutation::Project => Self::Project(decode(input)?),
            Mutation::RenameProject => Self::RenameProject(decode(input)?),
            Mutation::DeleteProject => Self::DeleteProject(decode(input)?),
            Mutation::Create => Self::Create(memory::creation(input)?),
            Mutation::Update | Mutation::Archive | Mutation::Restore | Mutation::Purge => {
                Self::Edit(Box::new(memory::Edit::parse(db, kind, input).await?))
            }
            Mutation::Link => Self::Link(graph::LinkAction::Add, decode(input)?),
            Mutation::Unlink => Self::Link(graph::LinkAction::Remove, decode(input)?),
            Mutation::Capture => Self::Capture(capture::parse(input)?),
            Mutation::Merge => Self::Merge(decode(input)?),
            Mutation::Undo => Self::Undo(decode(input)?),
        })
    }

    async fn apply(self, db: &mut Db, actor: &str) -> Result<Outcome> {
        Ok(match self {
            Self::Project(project) => {
                let name = anki_domain::label(&project.name, 128)?;
                let id = create_project(db, actor, &name).await?;
                Outcome::Project { id, name }
            }
            Self::RenameProject(request) => {
                let (id, name) = projects::rename(db, actor, request).await?;
                Outcome::Project { id, name }
            }
            Self::DeleteProject(request) => {
                Outcome::DeletedProject(projects::delete(db, actor, request).await?)
            }
            Self::Create(fields) => Outcome::Created(memory::insert(db, actor, fields).await?),
            Self::Edit(edit) => Outcome::Edited(memory::apply(db, actor, *edit).await?),
            Self::Link(action, edge) => Outcome::Link(graph::apply(db, actor, action, edge).await?),
            Self::Capture(batch) => {
                Outcome::Capture(AUTOMATIC.scope((), capture::save(db, actor, batch)).await?)
            }
            Self::Merge(request) => {
                Outcome::Merge(maintenance::execute_merge(db, actor, request).await?)
            }
            Self::Undo(request) => Outcome::Undo(maintenance::undo(db, actor, &request.id).await?),
        })
    }
}

struct Retry {
    key: String,
    fingerprint: Vec<u8>,
}

impl Retry {
    fn extract(kind: Mutation, input: &mut Value) -> Result<Option<Self>> {
        if kind == Mutation::Merge
            && input["preview"] == false
            && input["preview_token"].as_str().is_none_or(str::is_empty)
        {
            return Err(invalid(
                "Apply requires a preview_token from a fresh merge preview",
            ));
        }
        if !matches!(kind, Mutation::Create | Mutation::Merge | Mutation::Capture) {
            return Ok(None);
        }
        let key = input
            .as_object_mut()
            .and_then(|object| object.remove("idempotency_key"))
            .and_then(|v| Uuid::parse_str(v.as_str()?).ok())
            .ok_or_else(|| invalid("A UUID Idempotency-Key is required"))?
            .to_string();
        // Preserve the original wire representation, including explicit nulls
        // and omitted defaults. Check replays before interpreting the payload.
        input.sort_all_objects();
        let fingerprint =
            Sha256::digest(serde_json::to_vec(&(kind.name(), input)).map_err(|_| internal())?)
                .to_vec();
        Ok(Some(Self { key, fingerprint }))
    }

    async fn replay(&self, db: &mut Db, actor: &str, kind: Mutation) -> Result<Option<Outcome>> {
        let cached: Option<(Vec<u8>, String)> = sqlx::query_as(
            "SELECT fingerprint,resource_id FROM idempotency WHERE actor=? AND key=?",
        )
        .bind(actor)
        .bind(&self.key)
        .fetch_optional(&mut *db)
        .await?;
        let Some((old, id)) = cached else {
            return Ok(None);
        };
        if old != self.fingerprint {
            return Err(conflict(
                "Idempotency key already used with different input",
            ));
        }
        Ok(Some(match kind {
            Mutation::Create => Outcome::Created(memory::load(db, &id, Some(1)).await?),
            Mutation::Capture => {
                Outcome::Capture(serde_json::from_str(&id).map_err(|_| internal())?)
            }
            Mutation::Merge => Outcome::Merge(maintenance::receipt(db, &id).await?),
            _ => return Err(internal()),
        }))
    }

    async fn record(self, db: &mut Db, actor: &str, result: &Outcome) -> Result<()> {
        let resource = match result {
            Outcome::Created(memory) => memory.id.clone(),
            Outcome::Merge(maintenance::MergeResult::Applied { id, .. }) => id.clone(),
            Outcome::Merge(maintenance::MergeResult::Preview { .. }) => return Ok(()),
            // Capture receipts contain counts and IDs only, never original text.
            Outcome::Capture(receipt) => serde_json::to_string(receipt).map_err(|_| internal())?,
            _ => return Err(internal()),
        };
        sqlx::query("INSERT INTO idempotency(actor,key,fingerprint,resource_id) VALUES(?,?,?,?)")
            .bind(actor)
            .bind(self.key)
            .bind(self.fingerprint)
            .bind(resource)
            .execute(db)
            .await?;
        Ok(())
    }
}

impl Service {
    pub(super) async fn write(
        &self,
        actor: &str,
        kind: Mutation,
        mut input: Value,
    ) -> Result<Value> {
        let preview = kind == Mutation::Merge && input.get("preview").is_none_or(|v| v == true);
        let (_permit, mut tx) = if preview {
            (None, self.pool.begin().await?)
        } else {
            let (permit, tx) = self.begin_write().await?;
            (Some(permit), tx)
        };
        let retry = Retry::extract(kind, &mut input)?;
        let result = if let Some(key) = &retry
            && let Some(result) = key.replay(&mut tx, actor, kind).await?
        {
            result
        } else {
            let result = Command::parse(&mut tx, kind, input)
                .await?
                .apply(&mut tx, actor)
                .await?;
            if let Some(key) = retry {
                key.record(&mut tx, actor, &result).await?;
            }
            result
        };
        if preview {
            tx.rollback().await?;
        } else {
            tx.commit().await?;
        }
        serde_json::to_value(result).map_err(|_| internal())
    }
}
