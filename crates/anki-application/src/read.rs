use super::*;
use anki_domain::Kind;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Query {
    pub project: Option<String>,
    pub all_projects: bool,
    pub root: Option<String>,
    pub depth: Option<i64>,
    pub limit: Option<i64>,
    pub reason: Option<review::Reason>,
    pub offset: Option<i64>,
    cursor: Option<String>,
    status: Option<String>,
    kind: Option<Kind>,
    tag: Option<String>,
}

impl Query {
    pub fn limit(&self, default: i64, max: i64) -> Result<i64> {
        let limit = self.limit.unwrap_or(default);
        if !(1..=max).contains(&limit) {
            return Err(invalid("Limit out of range"));
        }
        Ok(limit)
    }
}
pub async fn project_by_name<'a>(
    db: impl sqlx::Executor<'a, Database = sqlx::Sqlite>,
    name: &str,
) -> Result<Option<String>> {
    anki_domain::validate_capture_project_name(name)?;
    Ok(
        sqlx::query_scalar("SELECT id FROM projects WHERE name=? COLLATE NOCASE")
            .bind(name)
            .fetch_optional(db)
            .await?,
    )
}

pub async fn project_exists(db: &mut Db, project: &str) -> Result<()> {
    sqlx::query("SELECT 1 FROM projects WHERE id=?")
        .bind(project)
        .fetch_one(db)
        .await?;
    Ok(())
}

pub(super) async fn execute(db: &mut Db, op: QueryKind, input: Value) -> Result<Value> {
    match op {
        QueryKind::Projects => {
            let projects: Vec<Json<Value>> = sqlx::query_scalar(
                "SELECT json_object('id',id,'name',name) FROM projects ORDER BY name,id",
            )
            .fetch_all(db)
            .await?;
            Ok(json!({"projects":projects}))
        }
        QueryKind::ProjectDeletionPreview => Ok(json!(
            projects::preview(db, decode::<ById>(input)?.id).await?
        )),
        QueryKind::Get => memory::get(db, &decode::<ById>(input)?.id).await,
        QueryKind::Overview => graph::overview::page(db, input).await,
        QueryKind::Revisions => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct History {
                id: String,
                limit: Option<i64>,
                before: Option<i64>,
            }
            let q: History = decode(input)?;
            let limit = q.limit.unwrap_or(50);
            if !(1..=100).contains(&limit) || q.before.is_some_and(|v| v < 1) {
                return Err(invalid("Invalid history limit"));
            }
            sqlx::query("SELECT 1 FROM memories WHERE id=?")
                .bind(&q.id)
                .fetch_one(&mut *db)
                .await?;
            let items: Vec<Json<Value>> = sqlx::query_scalar(
                "SELECT snapshot FROM memory_revisions
                WHERE memory_id=? AND revision<? ORDER BY revision DESC LIMIT ?",
            )
            .bind(&q.id)
            .bind(q.before.unwrap_or(i64::MAX))
            .bind(limit)
            .fetch_all(db)
            .await?;
            Ok(json!({"revisions":items}))
        }
        QueryKind::Graph => {
            let q = scoped(db, input).await?;
            graph::browse(db, q).await
        }
        QueryKind::Review => {
            let q = scoped(db, input).await?;
            review::candidates(db, q).await
        }
        QueryKind::Memories => {
            let q = scoped(db, input).await?;
            list(db, q).await
        }
        QueryKind::Activity => {
            let q = scoped(db, input).await?;
            let events: Vec<Json<Value>> = sqlx::query_scalar(
                "SELECT json_object(
                        'id',a.id,'actor',actor,'operation',operation,'resource_id',resource_id,
                        'revision',a.revision,'created_at',a.created_at,'details',json(details))
                        FROM activity a WHERE ?1 OR NOT EXISTS (
                            SELECT 1 FROM json_each(details,'$.projects')
                            WHERE value IS NOT ?2
                        ) ORDER BY seq DESC LIMIT ?3",
            )
            .bind(q.all_projects)
            .bind(&q.project)
            .bind(q.limit(50, 500)?)
            .fetch_all(db)
            .await?;
            Ok(json!({"events":events}))
        }
    }
}

async fn scoped(db: &mut Db, input: Value) -> Result<Query> {
    let q: Query = decode(input)?;
    if let Some(project) = &q.project {
        if q.all_projects {
            return Err(invalid("Conflicting scope"));
        }
        project_exists(db, project).await?;
    }
    Ok(q)
}

async fn list(db: &mut Db, q: Query) -> Result<Value> {
    let limit = q.limit(50, 500)?;
    let status = match q.status.as_deref().unwrap_or("active") {
        "all" => None,
        s => Some(decode::<Status>(json!(s))?.as_str()),
    };
    let tag = q.tag.as_deref().map(anki_domain::tag).transpose()?;
    if let Some(c) = &q.cursor
        && c.strip_prefix("mem_")
            .is_none_or(|s| Uuid::parse_str(s).is_err())
    {
        return Err(invalid("Invalid cursor"));
    }
    // UUIDv7 keysets don't shift under updates and avoid scanning offsets.
    let mut items:Vec<Json<Value>>=sqlx::query_scalar("SELECT json_object(
        'id',id,'title',title,'summary',summary,'kind',kind,'project_id',project_id,'tags',json(tags),
        'importance',importance,'status',status,'revision',revision,'created_at',created_at,
        'updated_at',updated_at,'created_by',created_by,'updated_by',updated_by)
        FROM memories m WHERE (?1 OR project_id IS NULL OR project_id=?2)
        AND (?3 IS NULL OR status=?3) AND (?4 IS NULL OR kind=?4)
        AND (?5 IS NULL OR EXISTS (SELECT 1 FROM memory_tags WHERE memory_id=m.id AND tag=?5))
        AND id < ?6 ORDER BY id DESC LIMIT ?7")
        .bind(q.all_projects).bind(&q.project).bind(status).bind(q.kind.map(Kind::as_str))
        .bind(tag).bind(q.cursor.as_deref().unwrap_or("~")).bind(limit+1).fetch_all(db).await?;
    let next = if items.len() > limit as usize {
        items.pop();
        items.last().map(|m| &m["id"])
    } else {
        None
    };
    Ok(json!({"memories":items,"next_cursor":next}))
}
