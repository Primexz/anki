use super::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Project {
    pub id: String,
    pub name: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Projects {
    pub projects: Vec<Project>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Reference {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Memory {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub content: String,
    pub project_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub importance: String,
    pub revision: u64,
    pub tags: Vec<String>,
    pub references: Vec<Reference>,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct SearchHit {
    pub id: String,
    pub title: String,
    pub snippet: String,
    pub revision: u64,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, Value>,
}
#[derive(Debug, Deserialize, Serialize)]
pub struct Results {
    pub results: Vec<SearchHit>,
    #[serde(flatten)]
    pub metadata: serde_json::Map<String, Value>,
}

#[derive(Deserialize, Serialize)]
pub struct Credential {
    pub id: String,
    pub name: String,
    pub token: String,
}

pub fn segment(id: &str) -> Result<&str> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid identifier"
    );
    Ok(id)
}

impl Client {
    pub async fn projects(&self) -> Result<Projects> {
        self.send("GET", "/projects", None::<&Value>, None, None)
            .await
    }
    pub async fn create_project(&self, name: &str) -> Result<Project> {
        self.send(
            "POST",
            "/projects",
            Some(&serde_json::json!({"name":name})),
            None,
            None,
        )
        .await
    }
    pub async fn create_credential(&self, name: &str) -> Result<Credential> {
        self.send(
            "POST",
            "/admin/credentials",
            Some(&serde_json::json!({"name":name})),
            None,
            None,
        )
        .await
    }
    pub async fn get(&self, id: &str) -> Result<Memory> {
        self.send(
            "GET",
            &format!("/memories/{}", segment(id)?),
            None::<&Value>,
            None,
            None,
        )
        .await
    }
    pub async fn remember(&self, input: &Value, key: Option<Uuid>) -> Result<Memory> {
        self.send("POST", "/memories", Some(input), None, key).await
    }
    pub async fn edit(&self, id: &str, input: &Value, revision: u64) -> Result<Memory> {
        self.send(
            "PATCH",
            &format!("/memories/{}", segment(id)?),
            Some(input),
            Some(revision),
            None,
        )
        .await
    }
    pub async fn search(&self, query: &Value) -> Result<Results> {
        self.send("POST", "/search", Some(query), None, None).await
    }
    pub async fn recall(&self, query: &Value) -> Result<Results> {
        self.send("POST", "/recall", Some(query), None, None).await
    }
}
