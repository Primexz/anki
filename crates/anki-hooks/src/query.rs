//! Build a small query locally. Decline credential-like prompts, links,
//! assignments, free-form values and whole prompts, including short ones.
use serde_json::Value;
use std::collections::BTreeSet;

const TERMS: &str = "api auth authentication authorization axios axum backup build cache cargo ci cli code compiler config database debug deploy docker encryption error frontend git github graphql grpc hooks html http javascript json kubernetes linux logging migrations migration mcp memory oauth performance postgres postgresql python react redis refactor release rest rust schema search server session sql sqlite sqlx storage swift test tests testing timeout tokio typescript ui vue wasm web websocket";
const LOCAL_SHORT: &str = "bash bind data diff disk docs edit hash hook host init link logs main node page path port pull push repo tabs task text tool tree type unix urls view yaml zoom";
const STOP: &str = "about above again also another answer anything are below build can change check code come continue could current done explain file files find first from give good great hello help here how implement into issue just know last like look make more need next now okay only other please problem project read really remember repeat reply repository review same should show some start still take tell thank thanks that the them then there these they thing this those through time today update want what when where which while with work would write your yours";

fn identifier(word: &str) -> bool {
    word.contains(['.', '_'])
        || word.contains("::")
        || word
            .as_bytes()
            .windows(2)
            .any(|p| p[0].is_ascii_lowercase() && p[1].is_ascii_uppercase())
}

fn sensitive(word: &str) -> bool {
    [
        "password",
        "passcode",
        "pass-code",
        "pass_code",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "credential",
        "secret",
        "bearer",
        "private-key",
        "authorization:",
        "token=",
        "token:",
        "sk-",
        "ghp_",
        "github_pat_",
        "akia",
        "xoxb-",
        "anki_agent_",
        "anki_owner_",
        "eyj",
    ]
    .iter()
    .any(|needle| word.contains(needle))
        || matches!(
            word,
            "token" | "key" | "tokens" | "passphrase" | "credentials"
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Loopback,
    Remote,
    RemoteWithIdentifiers,
}

impl Scope {
    pub fn allows_identifiers(self) -> bool {
        self != Self::Remote
    }
}

pub fn topics(prompt: &str, scope: Scope) -> Option<String> {
    if prompt.len() > 8192
        || prompt.trim().starts_with('/')
        || anki_domain::check_secrets(prompt).is_err()
    {
        return None;
    }
    let mut terms = BTreeSet::new();
    let mut after_pass = false;
    for token in prompt.split_whitespace() {
        let start = token.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        let word = start.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        let lower = word.to_ascii_lowercase();
        if (after_pass && lower == "code")
            || sensitive(&token.to_ascii_lowercase())
            || sensitive(&lower)
            || token.contains(['=', '@'])
        {
            return None;
        }
        after_pass = start.eq_ignore_ascii_case("pass");
        if !(3..=48).contains(&word.len())
            || !word.starts_with(|c: char| c.is_ascii_alphabetic())
            || !word
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b':' | b'_'))
            || word.bytes().filter(u8::is_ascii_digit).count() > 3
            || STOP.split_whitespace().any(|w| w == lower)
        {
            continue;
        }
        if TERMS.split_whitespace().any(|w| w == lower) {
            terms.insert((1, lower));
        } else if scope.allows_identifiers() {
            if word
                .split(['.', '_', ':'])
                .any(|s| s.len() > 18 || s.bytes().filter(u8::is_ascii_uppercase).count() > 4)
            {
                continue;
            }
            if identifier(word) {
                terms.insert((0, word.to_owned()));
            } else if (word.len() >= 5 && word.chars().all(|c| c.is_ascii_alphabetic()))
                || (scope == Scope::Loopback && LOCAL_SHORT.split_whitespace().any(|w| w == lower))
            {
                terms.insert((2, lower));
            }
        }
    }
    let limit = if scope == Scope::Loopback { 8 } else { 5 };
    let count = prompt
        .split_whitespace()
        .count()
        .saturating_sub(1)
        .min(limit);
    let query = terms
        .into_iter()
        .take(count)
        .map(|(_, word)| word)
        .collect::<Vec<_>>()
        .join(" ");
    // Keep temporal qualifiers only alongside a topic.
    let has_topic = query
        .split_whitespace()
        .any(|term| !matches!(term, "previous" | "earlier" | "prior"));
    has_topic.then_some(query)
}

pub fn allows_semantic(query: &str) -> bool {
    query.split_whitespace().count() >= 2 && !query.split_whitespace().any(identifier)
}

pub fn semantic_match(hit: &Value) -> bool {
    let explanation = &hit["explanation"];
    let cosine = &explanation["cosine"];
    explanation["semantic"] == "enabled"
        && cosine["rank"].as_u64() == Some(1)
        && cosine["value"]
            .as_f64()
            .is_some_and(|s| (0.63..=1.0).contains(&s))
        && hit["score"].as_f64().is_some_and(|s| s > 0.0)
}

pub fn lexical_match(query: &str, hit: &Value) -> bool {
    relevant(
        query,
        hit["title"].as_str().unwrap_or_default(),
        hit["snippet"].as_str().unwrap_or_default(),
        &hit["explanation"],
        hit["score"].as_f64().unwrap_or_default(),
    )
}

fn relevant(query: &str, title: &str, snippet: &str, explanation: &Value, score: f64) -> bool {
    if query.is_empty() {
        return matches!(explanation["importance"].as_str(), Some("high" | "pinned"));
    }
    // Reciprocal-rank fusion uses 1/(60+rank) for lexical matches.
    if !score.is_finite() || score < 0.014 {
        return false;
    }
    let strong = |channel: &str| {
        explanation[channel]["rank"]
            .as_u64()
            .is_some_and(|r| (1..=6).contains(&r))
    };
    if strong("exact_title") && title.eq_ignore_ascii_case(query.trim()) {
        return true;
    }
    if strong("identifier") {
        return true;
    }
    if !strong("bm25") {
        return false;
    }
    let text = format!("{title} {snippet}").to_ascii_lowercase();
    let mut hits = 0;
    for term in query.split_whitespace() {
        if identifier(term) {
            if text
                .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '.' | ':'))
                .any(|word| word.trim_matches(['.', ':']).eq_ignore_ascii_case(term))
            {
                return true;
            }
        } else if text
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == term)
        {
            hits += 1;
        }
    }
    hits >= query.split_whitespace().count().min(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Scope::{Loopback, Remote, RemoteWithIdentifiers};
    use serde_json::json;

    #[test]
    fn local_topics_and_remote_minimization() {
        let prompt = "Please debug auth.refresh_token in Nightingale";
        let local = topics(prompt, Loopback).unwrap();
        assert!(local.contains("auth.refresh_token") && local.contains("nightingale"));
        assert_eq!(topics(prompt, Remote).unwrap(), "debug");
        assert!(topics("Check auth.refresh_token", Remote).is_none());
        for prompt in [
            "thanks",
            "please continue",
            "auth.refresh_token",
            "hello there",
            "Could you repeat the previous answer?",
            "Please explain the previous answer",
            "Previous or prior?",
            "debug password: hunter2",
            "debug Bearer test",
            "check api_key = 'private'",
            "test token secret",
            "debug ghp_notarealtoken",
            "lookup rust jane@example.org",
        ] {
            assert!(topics(prompt, Loopback).is_none(), "{prompt}");
        }
        assert_eq!(
            topics("Explain the previous migration", Loopback).as_deref(),
            Some("migration previous")
        );
        for scope in [Loopback, Remote, RemoteWithIdentifiers] {
            for label in [
                "passcode",
                "Pass-Code",
                "PASS_CODE",
                "pass code",
                "PaSs  \t\nCoDe",
            ] {
                assert!(topics(&format!("debug {label}: Blueberry"), scope).is_none());
            }
            assert!(topics("Debug why tests pass with this code", scope).is_some());
            assert!(topics("Tests pass. Code review for cache", scope).is_some());
        }
    }

    #[test]
    fn only_loopback_expands_sorted_topics() {
        assert_eq!(topics("Please REPO zero", Loopback).unwrap(), "repo");
        assert_eq!(topics("diff repo", Loopback).unwrap(), "diff");
        let prompt = "Please src.rs redis cache path diff repo logs zero zebra bravo parser kernel";
        assert_eq!(
            topics(prompt, Loopback).unwrap(),
            "src.rs cache redis bravo diff kernel logs parser"
        );
        assert_eq!(
            topics(prompt, RemoteWithIdentifiers).unwrap(),
            "src.rs cache redis bravo kernel"
        );
        assert_eq!(topics(prompt, Remote).unwrap(), "cache redis");
        let words = "auth cache cargo debug git redis rust sql";
        for scope in [Loopback, Remote, RemoteWithIdentifiers] {
            let count = if scope == Loopback { 7 } else { 5 };
            assert_eq!(
                topics(words, scope).unwrap().split_whitespace().count(),
                count
            );
            assert!(topics(&format!("{words} test pass code: Blueberry"), scope).is_none());
        }
    }

    #[test]
    fn only_a_confident_nearest_neighbor_can_fill_a_keyword_miss() {
        assert!(allows_semantic("stale values"));
        for query in [
            "",
            "debug",
            "auth.refresh_token debug",
            "resetCache timeout",
        ] {
            assert!(!allows_semantic(query));
        }
        let mut hit = json!({"score":0.016,"explanation":{
            "semantic":"enabled","cosine":{"rank":1,"value":0.63}
        }});
        assert!(semantic_match(&hit));
        for (rank, value) in [(1, 0.6299), (1, 1.01), (2, 0.99), (0, 0.99)] {
            hit["explanation"]["cosine"] = json!({"rank":rank,"value":value});
            assert!(!semantic_match(&hit));
        }
        hit["explanation"]["cosine"] = json!({"rank":1,"value":0.9});
        hit["explanation"]["semantic"] = json!("unavailable");
        assert!(!semantic_match(&hit));
    }

    #[test]
    fn exact_title_stands_alone_without_lexical_postings() {
        let prompt = "Please check Cache timeout";
        let query = topics(prompt, Loopback).unwrap();
        assert_eq!(query, "cache timeout");
        assert_ne!(
            topics("Cache timeout", Loopback).as_deref(),
            Some("cache timeout")
        );
        let exact = json!({"importance":"pinned","exact_title":{"rank":1,"rrf":4.0/61.0}});
        assert!(relevant(&query, "Cache timeout", "", &exact, 0.07));
        assert!(!relevant(&query, "Cache timeout", "", &exact, 0.001));
        assert!(!relevant(&query, "Cache timeouts", "", &exact, 0.07));
        assert!(!relevant(
            &query,
            "Cache timeout",
            "",
            &json!({"exact_title":{"rank":7}}),
            0.07
        ));
    }

    #[test]
    fn enforce_rank_and_topic_evidence() {
        let bm = json!({"bm25":{"rank":1}});
        assert!(relevant(
            "auth.refresh_token",
            "Use `auth.refresh_token`.",
            "",
            &bm,
            0.016
        ));
        for other in [
            "oauth.refresh_token",
            "auth.refresh_token_v2",
            "auth.refresh_token.old",
        ] {
            assert!(!relevant("auth.refresh_token", other, "", &bm, 0.016));
        }
        assert!(relevant("indexing", "indexing", "", &bm, 0.016));
        assert!(!relevant("indexing", "unrelated", "", &bm, 0.016));
        assert!(!relevant("indexing", "indexing", "", &bm, 0.001));
        assert!(!relevant(
            "indexing",
            "indexing",
            "",
            &json!({"graph":{"rank":1}}),
            0.02
        ));
        assert!(!relevant(
            "",
            "random",
            "",
            &json!({"importance":"normal"}),
            1.
        ));
        assert!(relevant(
            "",
            "pinned",
            "",
            &json!({"importance":"high"}),
            0.016
        ));
    }
}
