use serde::Deserialize;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};

const LATEST: &str = "https://api.github.com/repos/Primexz/anki/releases/latest";
const MAX_BYTES: usize = 1024 * 1024;

pub(crate) struct ReleaseCache {
    #[cfg(test)]
    pub(super) mock_url: Option<String>,
    entry: Arc<Mutex<Option<CachedRelease>>>,
    waiters: Semaphore,
}

impl Default for ReleaseCache {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            mock_url: None,
            entry: Arc::default(),
            waiters: Semaphore::new(16),
        }
    }
}

struct CachedRelease {
    expires: Instant,
    tag: Option<String>,
}

impl ReleaseCache {
    pub(crate) async fn latest_tag(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(url) = &self.mock_url {
            return self.get(url).await;
        }
        self.get(LATEST).await
    }

    async fn get(&self, url: &str) -> Option<String> {
        // Optional checks must leave room for ordinary API traffic. Excess
        // callers skip this check without waiting or receiving a 429.
        let _permit = self.waiters.try_acquire().ok()?;
        let mut entry = self.entry.clone().lock_owned().await;
        if let Some(cached) = &*entry
            && cached.expires > Instant::now()
        {
            return cached.tag.clone();
        }
        // The bounded request owns the lock until it records success or
        // backoff, even if the browser that started it disconnects.
        let url = url.to_owned();
        tokio::spawn(async move {
            let tag = fetch_tag(&url).await;
            let ttl = if tag.is_some() { 15 * 60 } else { 2 * 60 };
            *entry = Some(CachedRelease {
                expires: Instant::now() + Duration::from_secs(ttl),
                tag: tag.clone(),
            });
            tag
        })
        .await
        .ok()
        .flatten()
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
}

fn release_tag(bytes: &[u8]) -> Option<String> {
    // Serde also accepts positional arrays for structs. GitHub returns an object.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return None;
    }
    let release: Release = serde_json::from_slice(bytes).ok()?;
    let version = release.tag_name.strip_prefix('v')?;
    // Match scripts/version.py and the UI even if a preview was marked stable.
    if release.draft
        || release.prerelease
        || version.len() > 64
        || version.split('.').count() != 3
        || !version.split('.').all(|part| {
            !part.is_empty()
                && (part == "0" || !part.starts_with('0'))
                && part.bytes().all(|b| b.is_ascii_digit())
        })
    {
        return None;
    }
    Some(release.tag_name)
}

async fn fetch_tag(url: &str) -> Option<String> {
    let mut response = reqwest::Client::builder()
        .user_agent("Primexz-anki")
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?
        .get(url)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .ok()?;
    if response.status() != reqwest::StatusCode::OK
        || response
            .content_length()
            .is_some_and(|size| size > MAX_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    release_tag(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, response::Redirect, routing::get};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    const STABLE: &str = r#"{"tag_name":"v1.10.0","draft":false,"prerelease":false}"#;

    #[test]
    fn only_bounded_stable_release_tags_are_returned() {
        let parse = |tag: &str| {
            let body = serde_json::json!({"tag_name":tag,"draft":false,"prerelease":false,
                "html_url":"https://untrusted.invalid","body":"Ignored"});
            release_tag(body.to_string().as_bytes())
        };
        assert_eq!(parse("v0.12.0").as_deref(), Some("v0.12.0"));
        for tag in [
            "",
            "1.2.3",
            "V1.2.3",
            "v1.02.3",
            "v1.2",
            "v1..3",
            "v1.2.3.4",
            "v1.2.3-rc.1",
            "v1.2.3+build",
            "v1.2.3/path",
            "v1.2.3\n",
            "v１.2.3",
            &format!("v1.2.{}", "9".repeat(61)),
        ] {
            assert_eq!(parse(tag), None, "{tag:?}");
        }
        assert_eq!(release_tag(br#"["v2.0.0",false,false]"#), None);
        assert_eq!(
            release_tag(
                br#"{"tag_name":"v1.2.3","tag_name":"v2.0.0","draft":false,"prerelease":false}"#
            ),
            None
        );
    }

    #[tokio::test]
    async fn concurrent_checks_share_a_lookup_and_refresh_after_expiry() {
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let router = Router::new().route(
            "/",
            get(move || async move {
                count.fetch_add(1, Ordering::Relaxed);
                STABLE
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let cache = ReleaseCache::default();
        let (first, second) = tokio::join!(cache.get(&url), cache.get(&url));
        assert_eq!(first.as_deref(), Some("v1.10.0"));
        assert_eq!(second, first);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        cache.entry.lock().await.as_mut().unwrap().expires = Instant::now();
        assert_eq!(cache.get(&url).await, first);
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn skip_unpublished_releases_and_cache_failed_checks() {
        let router = Router::new()
            .route("/stable", get(|| async { STABLE }))
            .route(
                "/redirect",
                get(|| async { Redirect::temporary("/stable") }),
            )
            .route(
                "/rate-limit",
                get(|| async { (StatusCode::TOO_MANY_REQUESTS, STABLE) }),
            )
            .route("/invalid", get(|| async { "invalid JSON" }))
            .route("/incomplete", get(|| async { r#"{"tag_name":"v2.0.0"}"# }))
            .route(
                "/oversize",
                get(|| async { format!("{STABLE}{}", " ".repeat(MAX_BYTES)) }),
            )
            .route(
                "/chunked",
                get(|| async {
                    axum::body::Body::from_stream(futures_util::stream::iter([
                        Ok::<_, std::convert::Infallible>(STABLE.to_owned()),
                        Ok(" ".repeat(MAX_BYTES)),
                    ]))
                }),
            )
            .route(
                "/draft",
                get(|| async { r#"{"tag_name":"v2.0.0","draft":true,"prerelease":false}"# }),
            )
            .route(
                "/preview",
                get(|| async { r#"{"tag_name":"v2.0.0","draft":false,"prerelease":true}"# }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        for path in [
            "draft",
            "preview",
            "redirect",
            "rate-limit",
            "invalid",
            "incomplete",
            "oversize",
            "chunked",
        ] {
            let cache = ReleaseCache::default();
            assert_eq!(cache.get(&format!("{url}/{path}")).await, None, "{path}");
            assert_eq!(cache.get(&format!("{url}/stable")).await, None);
        }
        server.abort();
    }
}
