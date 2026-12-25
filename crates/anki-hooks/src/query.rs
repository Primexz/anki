//! Build a small query locally. Decline credential-like prompts, links,
//! assignments, free-form values and whole prompts, including short ones.
use std::collections::BTreeSet;

const TERMS: &str = "api auth authentication authorization axios axum backup build cache cargo ci cli code compiler config database debug deploy docker encryption error frontend git github graphql grpc hooks html http javascript json kubernetes linux logging migrations migration mcp memory oauth performance postgres postgresql python react redis refactor release rest rust schema search server session sql sqlite sqlx storage swift test tests testing timeout tokio typescript ui vue wasm web websocket";
const STOP: &str = "about above again also another anything are below build can change check code come continue could current done explain file files find first from give good great hello help here how implement into issue just know last like look make more need next now okay only other please problem project read really remember repository review same should show some start still take tell thank thanks that the them then there these they thing this those through time today update want what when where which while with work would write your yours";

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

pub fn topics(prompt: &str, identifiers: bool) -> Option<String> {
    if prompt.len() > 8192
        || prompt.trim().starts_with('/')
        || anki_domain::check_secrets(prompt).is_err()
    {
        return None;
    }
    let mut terms = BTreeSet::new();
    for token in prompt.split_whitespace() {
        let word = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let lower = word.to_ascii_lowercase();
        if sensitive(&token.to_ascii_lowercase()) || sensitive(&lower) || token.contains(['=', '@'])
        {
            return None;
        }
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
        } else if identifiers {
            if word
                .split(['.', '_', ':'])
                .any(|s| s.len() > 18 || s.bytes().filter(u8::is_ascii_uppercase).count() > 4)
            {
                continue;
            }
            if identifier(word) {
                terms.insert((0, word.to_owned()));
            } else if word.len() >= 5 && word.chars().all(|c| c.is_ascii_alphabetic()) {
                terms.insert((2, lower));
            }
        }
    }
    let count = prompt.split_whitespace().count().saturating_sub(1).min(5);
    let query = terms
        .into_iter()
        .take(count)
        .map(|(_, word)| word)
        .collect::<Vec<_>>()
        .join(" ");
    (!query.is_empty()).then_some(query)
}

pub fn relevant(
    query: &str,
    title: &str,
    snippet: &str,
    explanation: &serde_json::Value,
    score: f64,
) -> bool {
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
    use serde_json::json;

    #[test]
    fn local_topics_and_remote_minimization() {
        let prompt = "Please debug auth.refresh_token in Nightingale";
        let local = topics(prompt, true).unwrap();
        assert!(local.contains("auth.refresh_token") && local.contains("nightingale"));
        assert_eq!(topics(prompt, false).unwrap(), "debug");
        assert!(topics("Check auth.refresh_token", false).is_none());
        for prompt in [
            "thanks",
            "please continue",
            "auth.refresh_token",
            "hello there",
            "debug password: hunter2",
            "debug Bearer test",
            "check api_key = 'private'",
            "test token secret",
            "debug ghp_notarealtoken",
            "lookup rust jane@example.org",
        ] {
            assert!(topics(prompt, true).is_none(), "{prompt}");
        }
    }

    #[test]
    fn exact_title_stands_alone_without_lexical_postings() {
        let prompt = "Please check Cache timeout";
        let query = topics(prompt, true).unwrap();
        assert_eq!(query, "cache timeout");
        assert_ne!(
            topics("Cache timeout", true).as_deref(),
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
