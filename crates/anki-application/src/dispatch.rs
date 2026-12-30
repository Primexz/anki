//! Decode the wire format once, before handing work to domain operations.
use super::*;
use anki_retrieval::{SearchRequest, SearchResponse};

// These names are also persisted in retry fingerprints and exposed by OpenAPI.
macro_rules! operations {
    ($name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $name { $($variant),+ }

        impl $name {
            pub const fn name(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }

            pub(super) fn parse(value: &str) -> Option<Self> {
                match value { $($wire => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

operations!(QueryKind {
    Projects => "projects.list",
    ProjectDeletionPreview => "projects.deletion_preview",
    Memories => "memories.list",
    Get => "memories.get",
    Revisions => "memories.revisions",
    Graph => "graph",
    Overview => "graph.overview",
    Activity => "activity",
    Review => "maintenance.review",
});

operations!(Mutation {
    Project => "projects.create",
    RenameProject => "projects.rename",
    DeleteProject => "projects.delete",
    Create => "memories.create",
    Update => "memories.update",
    Archive => "memories.archive",
    Restore => "memories.restore",
    Purge => "memories.purge",
    Link => "relations.create",
    Unlink => "relations.delete",
    Capture => "capture",
    Merge => "maintenance.merge",
    Undo => "maintenance.undo",
});

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Operation {
    Read(QueryKind),
    Write(Mutation),
    Search,
    Recall,
    Reindex,
}

impl Operation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Read(query) => query.name(),
            Self::Write(command) => command.name(),
            Self::Search => "search",
            Self::Recall => "recall",
            Self::Reindex => "reindex",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "search" => Some(Self::Search),
            "recall" => Some(Self::Recall),
            "reindex" => Some(Self::Reindex),
            _ => QueryKind::parse(name)
                .map(Self::Read)
                .or_else(|| Mutation::parse(name).map(Self::Write)),
        }
    }
}

pub(super) fn authorize(actor: &str, owner_only: bool) -> Result<()> {
    if actor.trim().is_empty()
        || actor.len() > 128
        || actor.trim() != actor
        || actor.chars().any(char::is_control)
    {
        return Err(AppError::new(403, "forbidden", "Invalid actor"));
    }
    if owner_only && actor != "owner" {
        return Err(AppError::new(403, "forbidden", "Owner access required"));
    }
    Ok(())
}

pub(super) fn validate(input: &Value) -> Result<()> {
    let fields = input
        .as_object()
        .ok_or_else(|| invalid("Expected an object"))?;
    for key in [
        "actor",
        "created_at",
        "updated_at",
        "created_by",
        "updated_by",
        "owner",
        "is_owner",
    ] {
        if fields.contains_key(key) {
            return Err(invalid("Reserved field"));
        }
    }
    Ok(())
}

fn parameters(input: &mut Value) -> Result<()> {
    for key in ["limit", "depth", "budget", "before", "offset"] {
        if let Some(Value::String(s)) = input.get(key) {
            input[key] = json!(
                s.parse::<i64>()
                    .map_err(|_| invalid("Invalid numeric parameter"))?
            );
        }
    }
    for key in ["all_projects", "semantic", "explain"] {
        if let Some(Value::String(s)) = input.get(key) {
            input[key] = json!(
                s.parse::<bool>()
                    .map_err(|_| invalid("Invalid boolean parameter"))?
            );
        }
    }
    Ok(())
}

impl Service {
    /// Compatibility entry for callers that still use wire operation names.
    pub async fn execute(&self, actor: &str, name: &str, input: Value) -> Result<Value> {
        let Some(op) = Operation::parse(name) else {
            authorize(actor, false)?;
            validate(&input)?;
            return Err(missing());
        };
        self.dispatch(actor, op, input).await
    }

    pub async fn dispatch(&self, actor: &str, op: Operation, mut input: Value) -> Result<Value> {
        authorize(
            actor,
            matches!(
                op,
                Operation::Write(
                    Mutation::Purge | Mutation::RenameProject | Mutation::DeleteProject
                ) | Operation::Read(QueryKind::ProjectDeletionPreview)
                    | Operation::Reindex
            ),
        )?;
        validate(&input)?;
        match op {
            Operation::Search | Operation::Recall => {
                parameters(&mut input)?;
                let request = self.search_request(input).await?;
                serde_json::to_value(self.search(request).await?).map_err(|_| internal())
            }
            Operation::Read(kind) => {
                if !matches!(
                    kind,
                    QueryKind::Projects
                        | QueryKind::ProjectDeletionPreview
                        | QueryKind::Get
                        | QueryKind::Overview
                ) {
                    parameters(&mut input)?;
                }
                let mut tx = self.pool.begin().await?;
                let result = read::execute(&mut tx, kind, input).await?;
                tx.commit().await?;
                Ok(result)
            }
            Operation::Write(kind) => self.write(actor, kind, input).await,
            Operation::Reindex => {
                let _reservation = self.writes.reindex.try_lock().map_err(|_| reindexing())?;
                let _exclusive = self.writes.admission.write().await;
                anki_retrieval::reindex(&self.pool)
                    .await
                    .map_err(|_| internal())?;
                Ok(json!({"ok":true}))
            }
        }
    }

    async fn search_request(&self, mut input: Value) -> Result<SearchRequest> {
        let fields = input
            .as_object_mut()
            .ok_or_else(|| invalid("Expected an object"))?;
        if let Some(name) = fields.remove("project_name") {
            if fields.contains_key("project") || fields.contains_key("all_projects") {
                return Err(invalid("Conflicting project scope"));
            }
            let name = name
                .as_str()
                .ok_or_else(|| invalid("Expected a project name"))?;
            // An unknown basename sees shared memories until the first write.
            if let Some(id) = read::project_by_name(&self.pool, name).await? {
                fields.insert("project".into(), Value::String(id));
            }
        }
        if let Some(Value::String(tag)) = fields.get_mut("tag") {
            *tag = anki_domain::tag(tag)?;
        }
        if input["limit"].as_i64() == Some(0) || input["budget"].as_i64() == Some(0) {
            return Err(invalid("Limit and budget must be positive"));
        }
        if input["budget"]
            .as_u64()
            .is_some_and(|budget| budget > MAX_TOKEN_BUDGET as u64)
        {
            return Err(invalid(&format!(
                "Search budget cannot exceed {MAX_TOKEN_BUDGET} tokens"
            )));
        }
        serde_json::from_value(input).map_err(|_| invalid("Invalid search request"))
    }

    async fn search(&self, request: SearchRequest) -> Result<SearchResponse> {
        anki_retrieval::search_typed(&self.pool, request)
            .await
            .map_err(|e| {
                if e.downcast_ref::<sqlx::Error>().is_some() {
                    internal()
                } else {
                    invalid("Invalid search request")
                }
            })
    }
}
