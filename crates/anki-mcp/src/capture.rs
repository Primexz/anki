use crate::{
    Anki,
    input::{Automatic, Capture, CaptureImportance, CaptureKind, SkipReason},
};
use anki_client_core::{ApiError, AutomationMode, capture};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

pub(super) const INVALID_SKIP: &str = "Include skip_reason exactly when memories is empty. Choose no_durable_facts, already_known, insufficient_evidence or sensitive_content.";

// IDs are opaque. An underscore can mask a credential prefix from
// word-boundary checks, so check the suffixes too.
fn valid_id(id: &str) -> bool {
    id.len() <= 128
        && anki_client_core::segment(id).is_ok()
        && anki_domain::validate_capture("Identifier", id).is_ok()
        && id.match_indices('_').all(|(i, _)| {
            let suffix = &id[i + 1..];
            suffix.len() < 16 || anki_domain::validate_capture("Identifier", suffix).is_ok()
        })
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    saved: usize,
    duplicates: usize,
    ids: Vec<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    project_id: Option<String>,
}

impl Receipt {
    fn validate(&self, body: &Value, count: usize) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        let project_ok = match &self.project_id {
            Some(id) => {
                valid_id(id) && (body["project_id"] == *id || body.get("project_name").is_some())
            }
            None => body.get("project_id").is_none() && body.get("project_name").is_none(),
        };
        ensure!(
            self.saved.checked_add(self.duplicates) == Some(count)
                && self.ids.len() == self.saved
                && self.ids.iter().all(|id| valid_id(id) && seen.insert(id))
                && project_ok,
            "Invalid capture receipt"
        );
        Ok(())
    }
}

impl Anki {
    // Honor opt-out even if config changes during a long-lived MCP session.
    pub(super) fn capture_allowed(&self) -> bool {
        self.automation != AutomationMode::Off && capture::enabled(&self.home).unwrap_or(false)
    }

    // At most four references on each of four project memories. Share one
    // checkout snapshot and deadline across the entire validated batch.
    fn enrich_references(&self, args: &mut Capture, batch: &[u8]) -> Result<bool> {
        let mut refs: Vec<_> = args
            .memories
            .iter()
            .flat_map(|memory| memory.references.iter().flatten().cloned())
            .collect();
        if refs.is_empty() || !self.identifiers_allowed() {
            return Ok(false);
        }
        if let Some(id) = args.review_id {
            capture::enrich_review(&self.home, id, &self.cwd, batch, &mut refs)?;
        } else {
            anki_client_core::git::enrich(&self.cwd, &mut refs);
        }
        let mut remaining = refs.as_slice();
        let mut enriched = false;
        for original in args
            .memories
            .iter_mut()
            .filter_map(|m| m.references.as_deref_mut())
        {
            let (candidate, rest) = remaining.split_at(original.len());
            remaining = rest;
            if candidate != original {
                anki_domain::validate_capture_metadata(
                    &[],
                    candidate,
                    anki_domain::Importance::Normal,
                )
                .map_err(|_| anyhow::anyhow!("Invalid capture metadata"))?;
                original.clone_from_slice(candidate);
                enriched = true;
            }
        }
        Ok(enriched)
    }

    fn prepare_capture(&self, args: &Capture, batch: &[u8], enriched: bool) -> Result<Value> {
        ensure!(self.capture_allowed(), "Automatic capture is disabled");
        ensure!(
            !enriched || self.identifiers_allowed(),
            "Git metadata disabled"
        );
        let mut body = json!({"memories": args.memories});
        if let Some(ids) = &args.focus_ids {
            body["focus_ids"] = json!(ids);
        }
        if args
            .memories
            .iter()
            .any(|m| !matches!(m.kind, CaptureKind::Preference))
        {
            if let Some(id) = anki_client_core::project_in(&self.cwd)? {
                ensure!(valid_id(&id), "Invalid project");
                body["project_id"] = json!(id);
            } else {
                body["project_name"] = json!(capture::project_name(&self.cwd)?.context(
                    "Project capture requires a linked project or a safe Git repository name"
                )?);
            }
        }
        if let Some(id) = args.review_id {
            capture::validate_review(&self.home, id, &self.cwd, batch)?;
        }
        Ok(body)
    }

    pub(super) async fn capture(&self, mut args: Capture) -> Result<Value> {
        ensure!(self.capture_allowed(), "Automatic capture is disabled");
        ensure!(
            args.memories.is_empty() == args.skip_reason.is_some(),
            INVALID_SKIP
        );
        ensure!(args.memories.len() <= 4, "Too many memories");
        let focus = args.focus_ids.as_deref().unwrap_or_default();
        ensure!(
            focus.len() <= 8 && focus.iter().all(|id| valid_id(id)),
            "Invalid focus IDs"
        );
        let mut seen = std::collections::HashSet::new();
        args.focus_ids = args.focus_ids.filter(|ids| !ids.is_empty()).map(|mut ids| {
            ids.retain(|id| seen.insert(id.clone()));
            ids
        });
        // A hints-only request can reach the server. Keep it on the ordinary
        // idempotent path, with the skip reason confined to this client.
        if let Some(reason) = &args.skip_reason
            && args.focus_ids.is_none()
        {
            if let Some(id) = args.review_id {
                capture::skip_review(
                    &self.home,
                    id,
                    &self.cwd,
                    &serde_json::to_vec(reason)?,
                    matches!(reason, SkipReason::NoDurableFacts),
                )?;
            }
            return Ok(serde_json::to_value(Receipt::default())?);
        }
        for memory in &mut args.memories {
            memory.title = memory.title.trim().to_owned();
            memory.content = memory.content.trim().to_owned();
            anki_domain::validate_capture(&memory.title, &memory.content).map_err(|_| {
                anyhow::anyhow!("Capture requires short, non-sensitive facts in your own words")
            })?;
            let references = memory.references.as_deref().unwrap_or_default();
            ensure!(
                references.is_empty() || !matches!(memory.kind, CaptureKind::Preference),
                "Shared preferences cannot reference project files"
            );
            anki_domain::validate_capture_metadata(
                memory.tags.as_deref().unwrap_or_default(),
                references,
                match memory.importance {
                    Some(CaptureImportance::High) => anki_domain::Importance::High,
                    _ => anki_domain::Importance::Normal,
                },
            )
            .map_err(|_| anyhow::anyhow!("Invalid capture metadata"))?;
        }
        // Bind the normalized user input and hint IDs, never the transient
        // checkout. The review pins generated evidence separately for retries.
        let batch = match &args.focus_ids {
            Some(ids) => serde_json::to_vec(&(&args.memories, ids))?,
            None => serde_json::to_vec(&args.memories)?,
        };
        let enriched = self.enrich_references(&mut args, &batch)?;
        let mut body = self.prepare_capture(&args, &batch, enriched)?;
        if args.focus_ids.is_some() {
            // Legacy servers reject unknown capture fields. A failed capability
            // check must not prevent ordinary notes from being saved.
            let status = self.client.request("GET", "/status", None, None);
            let supported = matches!(timeout(Duration::from_secs(1), status).await,
                Ok(Ok(value)) if value["background_maintenance"] == true);
            ensure!(
                self.prepare_capture(&args, &batch, enriched)? == body,
                "Capture scope changed"
            );
            let send_hints = match args.review_id {
                Some(id) => capture::bind_hints(&self.home, id, &batch, supported)?,
                None => supported,
            };
            if !send_hints {
                args.focus_ids = None;
                body.as_object_mut().unwrap().remove("focus_ids");
            }
        }
        let receipt = if args.memories.is_empty() && args.focus_ids.is_none() {
            Receipt::default()
        } else {
            let key = args.review_id.unwrap_or_else(Uuid::new_v4);
            let send = || {
                self.client.send::<Automatic<Receipt>, _>(
                    "POST",
                    "/capture",
                    Some(&body),
                    None,
                    Some(key),
                )
            };
            let Automatic(receipt) = match send().await {
                Err(err) if transient(&err) => {
                    sleep(Duration::from_millis(100)).await;
                    ensure!(
                        self.prepare_capture(&args, &batch, enriched)? == body,
                        "Capture scope changed"
                    );
                    send().await?
                }
                result => result?,
            };
            receipt.validate(&body, args.memories.len())?;
            receipt
        };
        // Never retry a committed save because local Stop bookkeeping failed.
        if let Some(id) = args.review_id {
            let _ = capture::complete(&self.home, id, &batch);
        }
        Ok(serde_json::to_value(receipt)?)
    }
}

fn transient(err: &anyhow::Error) -> bool {
    if let Some(api) = err.downcast_ref::<ApiError>() {
        return matches!(api.code.as_str(), "busy" | "timeout" | "unavailable");
    }
    if let Some(http) = err.downcast_ref::<reqwest::Error>() {
        return http.is_timeout() || http.is_connect() || http.is_request() || http.is_body();
    }
    // The client only exposes text for non-JSON gateway failures.
    matches!(
        err.to_string().as_str(),
        "Anki server returned HTTP 502 Bad Gateway"
            | "Anki server returned HTTP 503 Service Unavailable"
            | "Anki server returned HTTP 504 Gateway Timeout"
    )
}

#[cfg(test)]
mod tests;
