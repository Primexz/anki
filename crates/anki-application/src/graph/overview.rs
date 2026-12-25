use super::*;

const NODE_LIMIT: usize = 500;
const EDGE_LIMIT: usize = 2000;

// Keep relations as the outer keyset scan. Joining the endpoints directly
// can make SQLite walk backlinks and sort the remaining edges on every page
// once ANALYZE has collected statistics.
const EDGES: &str = "
    WITH visible AS NOT MATERIALIZED (
        SELECT id FROM memories m WHERE status!='archived'
        AND NOT EXISTS(SELECT 1 FROM redirects WHERE source=m.id)
    )
    SELECT json_object('source',r.source,'target',r.target,'relation',r.relation)
    FROM relations r
    WHERE (r.source,r.target,r.relation) > (?,?,?)
    AND EXISTS(SELECT 1 FROM visible WHERE id=r.source)
    AND EXISTS(SELECT 1 FROM visible WHERE id=r.target)
    ORDER BY r.source,r.target,r.relation LIMIT ?";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    cursor: Option<String>,
}

enum Cursor<'a> {
    Nodes(&'a str),
    Edges(&'a str, &'a str, &'a str),
}

fn memory_id(id: &str) -> bool {
    id.strip_prefix("mem_")
        .is_some_and(|s| Uuid::parse_str(s).is_ok_and(|uuid| uuid.to_string() == s))
}

fn parse(cursor: Option<&str>) -> Result<Cursor<'_>> {
    let Some(cursor) = cursor else {
        return Ok(Cursor::Nodes("~"));
    };
    if cursor.len() > 100 {
        return Err(invalid("Invalid graph cursor"));
    }
    match cursor.split('.').collect::<Vec<_>>().as_slice() {
        ["n", id] if memory_id(id) => Ok(Cursor::Nodes(id)),
        ["e", source, target, relation]
            if source != target
                && memory_id(source)
                && memory_id(target)
                && serde_json::from_value::<Relation>(json!(relation)).is_ok() =>
        {
            Ok(Cursor::Edges(source, target, relation))
        }
        _ => Err(invalid("Invalid graph cursor")),
    }
}

pub async fn page(db: &mut Db, input: Value) -> Result<Value> {
    let query: Query = decode(input)?;
    let mut nodes: Vec<Json<Value>> = Vec::new();
    // Finish the node keyset before walking links. An edge can connect any
    // two visible nodes, including nodes returned on different pages.
    let (source, target, relation) = match parse(query.cursor.as_deref())? {
        Cursor::Nodes(before) => {
            nodes = sqlx::query_scalar(
                "SELECT json_object('id',id,'title',title,'kind',kind,'project_id',project_id,
                    'revision',revision,'status',status)
                 FROM memories m WHERE id < ? AND status!='archived'
                 AND NOT EXISTS(SELECT 1 FROM redirects WHERE source=m.id)
                 ORDER BY id DESC LIMIT ?",
            )
            .bind(before)
            .bind((NODE_LIMIT + 1) as i64)
            .fetch_all(&mut *db)
            .await?;
            if nodes.len() > NODE_LIMIT {
                nodes.pop();
                let id = nodes[NODE_LIMIT - 1]["id"].as_str().ok_or_else(internal)?;
                return Ok(json!({"nodes":nodes,"edges":[],"next_cursor":format!("n.{id}")}));
            }
            ("", "", "")
        }
        Cursor::Edges(source, target, relation) => (source, target, relation),
    };

    let mut edges: Vec<Json<Edge>> = sqlx::query_scalar(EDGES)
        .bind(source)
        .bind(target)
        .bind(relation)
        .bind((EDGE_LIMIT + 1) as i64)
        .fetch_all(db)
        .await?;
    let next = if edges.len() > EDGE_LIMIT {
        edges.pop();
        let edge = &edges[EDGE_LIMIT - 1];
        Some(format!(
            "e.{}.{}.{}",
            edge.source,
            edge.target,
            edge.relation.as_str()
        ))
    } else {
        None
    };
    Ok(json!({"nodes":nodes,"edges":edges,"next_cursor":next}))
}

#[tokio::test]
async fn analyzed_edge_pages_seek_in_key_order_without_sorting() -> Result<()> {
    use sqlx::Row;

    let home = tempfile::tempdir().unwrap();
    let service = Service::open(home.path().join("anki.db")).await?;
    let mut db = service.pool().acquire().await?;
    sqlx::query(
        r#"WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<32)
           INSERT INTO memories(id,title,summary,content,kind,tags,"references",importance,
               status,revision,created_at,created_by,updated_at,updated_by)
           SELECT printf('mem_%03d',n),'Title','','Body','fact','[]','[]','normal',
               'active',1,'now','owner','now','owner' FROM seq"#,
    )
    .execute(&mut *db)
    .await?;
    sqlx::query(
        "INSERT INTO relations SELECT s.id,t.id,'references'
         FROM memories s CROSS JOIN memories t WHERE s.id<>t.id",
    )
    .execute(&mut *db)
    .await?;
    sqlx::query("ANALYZE").execute(&mut *db).await?;
    let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("EXPLAIN QUERY PLAN ");
    let plan = query
        .push(EDGES)
        .build()
        .bind("")
        .bind("")
        .bind("")
        .bind((EDGE_LIMIT + 1) as i64)
        .fetch_all(&mut *db)
        .await?
        .iter()
        .map(|r| r.get::<String, _>("detail"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(plan.contains("SEARCH r USING COVERING INDEX "), "{plan}");
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");
    Ok(())
}
