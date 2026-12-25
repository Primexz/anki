use crate::error::{Error, Result};
use axum::{
    Json,
    http::{HeaderMap, Uri, header, uri::Authority},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const SESSION: &str = "anki_session";
const TTL: Duration = Duration::from_secs(12 * 3600);
type Hash = [u8; 32];

pub fn secret(prefix: &str) -> String {
    format!(
        "anki_{prefix}_{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}
fn digest(token: &str) -> Hash {
    Sha256::digest(token.as_bytes()).into()
}

struct Session {
    expires: Instant,
    host: String,
    secure: bool,
}
pub struct Auth {
    owner: Hash,
    bind: SocketAddr,
    allowed_hosts: Vec<String>,
    sessions: Mutex<HashMap<Hash, Session>>,
}
#[derive(Clone)]
pub struct Actor(pub String);
impl Actor {
    pub fn require_owner(&self) -> Result<()> {
        if self.0 != "owner" {
            return Err(Error::forbidden());
        }
        Ok(())
    }
}

fn one<'a>(headers: &'a HeaderMap, key: &str) -> Result<Option<&'a str>> {
    let mut values = headers.get_all(key).iter();
    let value = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| Error::invalid("Invalid header"))?;
    if values.next().is_some() {
        return Err(Error::invalid("Duplicate header"));
    }
    Ok(value)
}
fn cookie(headers: &HeaderMap) -> Result<Hash> {
    let mut values = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .filter_map(|(name, v)| (name == SESSION).then_some(v));
    let value = values.next().ok_or_else(Error::unauthorized)?;
    if values.next().is_some() {
        return Err(Error::unauthorized());
    }
    Ok(digest(value))
}
fn check_origin(headers: &HeaderMap, host: &str, required: bool) -> Result<bool> {
    let Some(origin) = one(headers, "origin")? else {
        return if required {
            Err(Error::forbidden())
        } else {
            Ok(false)
        };
    };
    let uri = origin.parse::<Uri>().map_err(|_| Error::forbidden())?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || !uri
            .authority()
            .is_some_and(|a| a.as_str().eq_ignore_ascii_case(host))
        || origin.contains('@')
        || uri.query().is_some()
        || uri.path() != "/"
    {
        return Err(Error::forbidden());
    }
    Ok(uri.scheme_str() == Some("https"))
}

impl Auth {
    pub async fn new(
        pool: &SqlitePool,
        owner: &str,
        bind: SocketAddr,
        allowed_hosts: Vec<String>,
    ) -> anyhow::Result<Self> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS server_credentials (
            id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL, digest BLOB UNIQUE NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        )",
        )
        .execute(pool)
        .await?;
        Ok(Self {
            owner: digest(owner),
            bind,
            allowed_hosts,
            sessions: Mutex::default(),
        })
    }
    pub fn host<'a>(&self, headers: &'a HeaderMap) -> Result<&'a str> {
        let host = one(headers, "host")?.ok_or_else(Error::forbidden)?;
        let authority = host.parse::<Authority>().map_err(|_| Error::forbidden())?;
        let name = authority.host();
        let ip = name
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .ok();
        let local = name.eq_ignore_ascii_case("localhost") || ip.is_some_and(|ip| ip.is_loopback());
        if host.contains('@')
            || !(local
                || ip == Some(self.bind.ip())
                || self
                    .allowed_hosts
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(host)))
        {
            return Err(Error::forbidden());
        }
        Ok(host)
    }
    pub async fn authenticate(
        &self,
        pool: &SqlitePool,
        headers: &HeaderMap,
        write: bool,
    ) -> Result<Actor> {
        if let Some(auth) = one(headers, "authorization")? {
            let Some((scheme, token)) = auth.split_once(' ') else {
                return Err(Error::unauthorized());
            };
            if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
                return Err(Error::unauthorized());
            }
            let hash = digest(token);
            if bool::from(hash.ct_eq(&self.owner)) {
                return Ok(Actor("owner".into()));
            }
            let id: Option<String> =
                sqlx::query_scalar("SELECT id FROM server_credentials WHERE digest=?")
                    .bind(hash.as_slice())
                    .fetch_optional(pool)
                    .await?;
            return id
                .map(|id| Actor(format!("agent:{id}")))
                .ok_or_else(Error::unauthorized);
        }
        let hash = cookie(headers)?;
        let host = self.host(headers)?;
        let secure = check_origin(headers, host, write)?;
        let sessions = self.sessions.lock().unwrap();
        let session = sessions.get(&hash).ok_or_else(Error::unauthorized)?;
        if session.expires <= Instant::now()
            || !session.host.eq_ignore_ascii_case(host)
            || (write && session.secure != secure)
        {
            return Err(Error::unauthorized());
        }
        Ok(Actor("owner".into()))
    }
    pub fn login(&self, headers: &HeaderMap, token: &str) -> Result<Response> {
        let host = self.host(headers)?;
        let secure = check_origin(headers, host, true)?;
        if !bool::from(digest(token).ct_eq(&self.owner)) {
            return Err(Error::unauthorized());
        }
        let mut sessions = self.sessions.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, s| s.expires > now);
        if let Ok(hash) = cookie(headers) {
            sessions.remove(&hash);
        }
        if sessions.len() >= 256 {
            return Err(Error::new(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "session_limit",
                "Too many active sessions",
            ));
        }
        let key = secret("session");
        sessions.insert(
            digest(&key),
            Session {
                host: host.into(),
                expires: now + TTL,
                secure,
            },
        );
        Ok(set_cookie(&key, TTL.as_secs(), secure))
    }
    pub fn logout(&self, headers: &HeaderMap) -> Result<Response> {
        let secure = check_origin(headers, self.host(headers)?, true)?;
        self.sessions.lock().unwrap().remove(&cookie(headers)?);
        Ok(set_cookie("", 0, secure))
    }
}
fn set_cookie(key: &str, age: u64, secure: bool) -> Response {
    let extra = if secure { "; Secure" } else { "" };
    let value =
        format!("{SESSION}={key}; Path=/api/1.0; Max-Age={age}; HttpOnly; SameSite=Strict{extra}");
    ([(header::SET_COOKIE, value)], Json(json!({"ok":true}))).into_response()
}

pub async fn credentials(pool: &SqlitePool, op: &str, input: &Value) -> Result<Value> {
    match op {
        "credentials.list" => {
            let rows: Vec<(String, String, String)> = sqlx::query_as(
                "SELECT id,name,created_at FROM server_credentials ORDER BY created_at,id",
            )
            .fetch_all(pool)
            .await?;
            Ok(
                json!({"credentials":rows.into_iter().map(|(id,name,created_at)|json!({"id":id,"name":name,"created_at":created_at})).collect::<Vec<_>>()}),
            )
        }
        "credentials.create" => {
            let name = input["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
                .ok_or_else(|| Error::invalid("Expected a credential name of 1–128 bytes"))?;
            let id = Uuid::new_v4().to_string();
            let token = secret("agent");
            sqlx::query("INSERT INTO server_credentials(id,name,digest) VALUES (?,?,?)")
                .bind(&id)
                .bind(name)
                .bind(digest(&token).as_slice())
                .execute(pool)
                .await?;
            Ok(json!({"id":id,"name":name,"token":token}))
        }
        _ => {
            let rows = sqlx::query("DELETE FROM server_credentials WHERE id=?")
                .bind(input["id"].as_str())
                .execute(pool)
                .await?;
            if rows.rows_affected() == 0 {
                return Err(Error::new(
                    axum::http::StatusCode::NOT_FOUND,
                    "not_found",
                    "Unknown credential",
                ));
            }
            Ok(json!({"revoked":true}))
        }
    }
}
