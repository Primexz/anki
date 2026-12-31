//! Generate documentation from the same route registry Axum uses.
use crate::{
    api::{Access, ROUTES},
    error::{REINDEX_GUIDANCE, RETRY_SECONDS},
    settings::{Overview, Settings},
};
use axum::Json;
use serde_json::{Value, json};
use utoipa::{OpenApi, ToSchema};

#[derive(ToSchema)]
#[allow(dead_code)]
struct ApiError {
    code: String,
    message: String,
}
#[derive(ToSchema)]
#[allow(dead_code)]
struct Failure {
    error: ApiError,
}
#[derive(ToSchema)]
#[allow(dead_code)]
struct Reference {
    path: String,
    #[schema(nullable = false)]
    symbol: Option<String>,
    #[schema(nullable = false)]
    branch: Option<String>,
    #[schema(nullable = false)]
    commit: Option<String>,
    #[schema(nullable = false)]
    hash: Option<String>,
}
#[derive(ToSchema)]
#[allow(dead_code)]
struct Memory {
    id: String,
    title: String,
    summary: String,
    content: String,
    kind: String,
    project_id: Option<String>,
    tags: Vec<String>,
    references: Vec<Reference>,
    importance: String,
    status: String,
    revision: u64,
    created_at: String,
    created_by: String,
    updated_at: String,
    updated_by: String,
}
#[derive(OpenApi)]
#[openapi(
    info(title = "Anki"),
    components(schemas(Memory, Reference, ApiError, Failure, Overview, Settings))
)]
struct Api;

fn properties(fields: &str) -> Value {
    let mut result = json!({});
    for name in fields.split_whitespace() {
        result[name] = match name {
            "tags" => json!({"type":"array","items":{"type":"string"}}),
            "references" => {
                json!({"type":"array","items":{"$ref":"#/components/schemas/Reference"}})
            }
            "projects" | "memories" | "relations" => {
                json!({"type":"array","items":{"type":"object"}})
            }
            "limit" | "revision" | "source_revision" | "target_revision" | "budget" | "depth"
            | "before" => json!({"type":"integer","minimum":1}),
            "explain" | "semantic" | "preview" | "startup" | "all_projects" => {
                json!({"type":"boolean"})
            }
            "project_id" => json!({"type":["string","null"]}),
            _ => json!({"type":"string"}),
        };
    }
    result
}

fn project_counts() -> Value {
    let fields = ["active", "archived", "superseded", "total"];
    let mut counts = json!({"type":"object","additionalProperties":false,"required":fields});
    for field in fields {
        counts["properties"][field] = json!({"type":"integer","minimum":0});
    }
    counts
}

pub async fn openapi() -> Json<Value> {
    let mut doc = json!(Api::openapi());
    doc["components"]["schemas"]["Reference"]["additionalProperties"] = json!(false);
    doc["components"]["securitySchemes"] = json!({
        "bearer":{"type":"http","scheme":"bearer"},
        "session":{"type":"apiKey","in":"cookie","name":"anki_session"}
    });
    // Overview flattens Settings via allOf. Its response must admit the
    // extra statistics, while a settings update must reject unknown keys.
    doc["components"]["schemas"]["Settings"]
        .as_object_mut()
        .unwrap()
        .remove("additionalProperties");
    let mut patch = doc["components"]["schemas"]["Settings"].clone();
    patch.as_object_mut().unwrap().remove("required");
    patch["minProperties"] = json!(1);
    patch["additionalProperties"] = json!(false);
    patch["description"] = json!(
        "Change only supplied fields. Explicit values persist across restarts and override config.toml. Search defaults apply to both search and recall. Zero weeks disables weekly retention."
    );
    doc["components"]["schemas"]["SettingsPatch"] = patch;
    for &endpoint in ROUTES {
        let op = endpoint.op;
        let mut params = Vec::new();
        for name in ["id", "action"] {
            if endpoint.path.contains(&format!("{{{name}}}")) {
                params.push(
                    json!({"name":name,"in":"path","required":true,"schema":{"type":"string"}}),
                );
            }
        }
        if endpoint.conditional() {
            params.push(json!({"name":"If-Match","in":"header","required":true,"schema":{"type":"string"},"example":"\"1\""}));
        }
        if endpoint.idempotent() {
            params.push(json!({"name":"Idempotency-Key","in":"header","required":true,"schema":{"type":"string","format":"uuid"}}));
        }
        let fields = match op {
            "login" => "token",
            "projects.create" | "credentials.create" => "name",
            "projects.rename" => "name expected_name",
            "projects.delete" => "confirm_name preview_token",
            "memories.list" => "project all_projects limit cursor status tag kind",
            "memories.create" | "memories.update" => {
                "title content summary kind tags references importance project_id"
            }
            "memories.restore" => "revision keep_current_project",
            "memories.revisions" => "limit before",
            "graph" => "project all_projects root limit depth",
            "graph.overview" => "cursor",
            "search" | "recall" => crate::api::SEARCH_FIELDS,
            "relations.create" | "relations.delete" => {
                "source target relation source_revision target_revision"
            }
            "activity" => "project all_projects limit",
            "maintenance.review" => "project all_projects limit offset reason",
            "maintenance.merge" => {
                "target source target_revision source_revision preview content preview_token"
            }
            "maintenance.undo" => "id",
            "backup" => "action path",
            "import" => "version projects memories relations",
            _ => "",
        };
        let mut body = Value::Null;
        if endpoint.method == "GET" {
            for (name, schema) in properties(fields).as_object().unwrap() {
                let schema = match (op, name.as_str()) {
                    ("maintenance.review", "limit") => {
                        json!({"type":"integer","minimum":1,"maximum":500})
                    }
                    ("maintenance.review", "offset") => {
                        json!({"type":"integer","minimum":0,"default":0,"description":"Number of matching candidates to skip across all selected reasons."})
                    }
                    ("maintenance.review", "reason") => {
                        json!({"type":"string","enum":["duplicate","similar","contradiction","stale","orphan"]})
                    }
                    _ => schema.clone(),
                };
                params.push(json!({"name":name,"in":"query","schema":schema}));
            }
        } else if !fields.is_empty() {
            let required = match op {
                "login" => vec!["token"],
                "projects.create" | "credentials.create" => vec!["name"],
                "projects.rename" => vec!["name", "expected_name"],
                "projects.delete" => vec!["confirm_name", "preview_token"],
                "memories.create" => vec!["title", "content", "project_id"],
                "relations.create" | "relations.delete" => vec!["source", "target", "relation"],
                "maintenance.merge" => {
                    vec!["source", "target", "source_revision", "target_revision"]
                }
                "maintenance.undo" => vec!["id"],
                "backup" => vec!["action"],
                "import" => vec!["memories"],
                _ => vec![],
            };
            body = json!({"required":!required.is_empty(),"content":{"application/json":{"schema":{"type":"object","properties":properties(fields),"required":required}}}});
        }
        if op == "memories.restore" {
            let schema = &mut body["content"]["application/json"]["schema"];
            schema["additionalProperties"] = json!(false);
            schema["properties"]["keep_current_project"] = json!({
                "type":"boolean","default":false,
                "description":"Restore historical fields in the current scope, including Shared if currently shared. Otherwise the historical project is restored."
            });
            schema["dependentRequired"] = json!({"keep_current_project":["revision"]});
        }
        if matches!(op, "projects.rename" | "projects.delete") {
            let schema = &mut body["content"]["application/json"]["schema"];
            schema["additionalProperties"] = json!(false);
            let props = &mut schema["properties"];
            if op == "projects.rename" {
                props["name"] = json!({"type":"string","minLength":1,"maxLength":128,
                    "description":"New name, trimmed to 1–128 UTF-8 bytes. Case-only changes are allowed."});
                props["expected_name"] = json!({"type":"string","minLength":1,"maxLength":128,
                    "description":"Current project name, matched exactly including case."});
            } else {
                props["confirm_name"] = json!({"type":"string","minLength":1,"maxLength":128,
                    "description":"Enter the exact name from the preview, including case and whitespace."});
                props["preview_token"] = json!({"type":"string","minLength":1,
                    "description":"Token from a fresh deletion preview for this project. Deletion permanently removes every memory in all three states and its history."});
            }
        }
        if matches!(op, "search" | "recall") {
            let schema = &mut body["content"]["application/json"]["schema"];
            schema["additionalProperties"] = json!(false);
            schema["properties"]["include_references"] = json!({
                "type":"boolean","default":false,
                "description":"Include complete references on matching project hits using only tokens left after rendering snippets. Shared and all-project results omit them."
            });
            schema["properties"]["budget"]["maximum"] = json!(crate::api::MAX_SEARCH_BUDGET);
            schema["properties"]["project_name"] = json!({
                "type":"string","minLength":1,"maxLength":128,
                "description":"Safe Git root basename, at most 128 bytes. A NOCASE match includes that project and shared memories. An unknown name searches only shared memories and creates no project."
            });
            schema["if"] = json!({"required":["project_name"]});
            schema["then"] =
                json!({"not":{"anyOf":[{"required":["project"]},{"required":["all_projects"]}]}});
        }
        if op == "capture" {
            body = json!({"required":true,"content":{"application/json":{"schema":{
                "type":"object","additionalProperties":false,"required":["memories"],
                "description":"Add up to four memories in a 128 KiB batch. Only preferences are shared. Specify a project for project-scoped entries. Supply focus_ids to queue existing memories for background review, including with an empty memories array. Exclude credentials, prompts, transcripts, tool output and recalled text. Reuse the same UUID only for an identical retry.",
                "properties":{
                    "project_id":{"type":"string","minLength":1,"maxLength":128,"pattern":"^[a-zA-Z0-9_-]+$"},
                    "project_name":{"type":"string","minLength":1,"maxLength":128,
                        "description":"Safe Git root basename up to 128 bytes. Start with a letter or digit. Only letters, digits, internal spaces, underscores, hyphens and non-final dots are allowed. Match with SQLite NOCASE or create on first write."},
                    "focus_ids":{"type":"array","maxItems":8,"items":{"type":"string","minLength":1,"maxLength":128,"pattern":"^[a-zA-Z0-9_-]+$"}},
                    "memories":{"type":"array","maxItems":4,"items":{
                        "type":"object","additionalProperties":false,"required":["kind","title","content"],
                        "properties":{
                            "kind":{"type":"string","enum":["fact","decision","preference","procedure","lesson","note","constraint","fix"],"description":"A fix is stored as a lesson."},
                            "title":{"type":"string","minLength":1,"maxLength":120,"description":"After trimming, at most 120 characters and 256 UTF-8 bytes."},
                            "content":{"type":"string","minLength":1,"maxLength":800,"description":"After trimming, at most 800 characters and eight lines."},
                            "tags":{"type":"array","maxItems":8,"items":{"type":"string","minLength":1,"maxLength":64}},
                            "references":{"type":"array","maxItems":4,"items":{"$ref":"#/components/schemas/Reference"}},
                            "importance":{"type":"string","enum":["normal","high"],"default":"normal"}
                        },
                        "if":{"properties":{"kind":{"const":"preference"}}},
                        "then":{"properties":{"references":{"maxItems":0}}}
                    }}
                },
                "if":{"properties":{"memories":{"contains":{"properties":{"kind":{"not":{"const":"preference"}}}}}}},
                "then":{"oneOf":[{"required":["project_id"]},{"required":["project_name"]}]},
                "else":{"if":{"required":["focus_ids"],"properties":{"focus_ids":{"minItems":1}}},
                    "then":{"not":{"required":["project_id","project_name"]}},
                    "else":{"not":{"anyOf":[{"required":["project_id"]},{"required":["project_name"]}]}}}
            }}}});
        }
        if endpoint.maintenance_action().is_some() {
            body = json!({"required":false,"content":{"application/json":{"schema":{"type":"object","additionalProperties":false}}}});
        }
        if op == "maintenance.merge" {
            let schema = &mut body["content"]["application/json"]["schema"];
            schema["properties"]["preview"]["default"] = json!(true);
            schema["properties"]["preview_token"]["description"] = json!(
                "Opaque token from a fresh preview, bound to the IDs, revisions, link versions and proposed content."
            );
            schema["if"] = json!({"required":["preview"],"properties":{"preview":{"const":false}}});
            schema["then"] = json!({"required":["preview_token"]});
            schema["description"] = json!(
                "Preview first. To apply, send preview=false with the preview token, both revisions and the same proposed content. Use a fresh Idempotency-Key for apply and reuse it only for identical retries."
            );
        }
        if op == "settings.update" {
            body = json!({"required":true,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/SettingsPatch"}}}});
        }
        if endpoint.explicit_purge() {
            body = json!({"required":false,"content":{"application/json":{"schema":{
                "type":"object","additionalProperties":false,
                "properties":{"confirm_merged_source":{"type":"boolean","default":false,
                    "description":"Set true only to permanently remove a merged source and its history. Use the source's own current revision from its revisions endpoint for If-Match. The target is preserved."}}
            }}}});
        }
        if matches!(op, "relations.create" | "relations.delete") {
            let schema = &mut body["content"]["application/json"]["schema"];
            schema["description"] = json!(
                "For supersedes include the current source_revision and target_revision. Omit both for other relations."
            );
            schema["if"] = json!({"properties":{"relation":{"const":"supersedes"}}});
            schema["then"] = json!({"required":["source_revision","target_revision"]});
            schema["else"] = json!({"not":{"anyOf":[{"required":["source_revision"]},{"required":["target_revision"]}]}});
        }
        let security = if endpoint.access == Access::Login {
            json!([])
        } else {
            json!([{"bearer":[]},{"session":[]}])
        };
        let summary = if endpoint.access == Access::Owner {
            format!("{op} (owner only)")
        } else {
            op.into()
        };
        let content = match op {
            "updates" => json!({"application/json":{"schema":{
                "type":"object","additionalProperties":false,"required":["installed_version","latest_tag"],
                "properties":{
                    "installed_version":{"type":"string","description":"Running Anki version without a v prefix."},
                    "latest_tag":{"type":["string","null"],"maxLength":65,
                        "pattern":r"^v(0|[1-9][0-9]*)(\.(0|[1-9][0-9]*)){2}$",
                        "description":"Latest stable Primexz/anki release tag, including the v prefix. Null when checks are disabled or unavailable."}
                }
            }}}),
            "projects.rename" => json!({"application/json":{"schema":{
                "type":"object","additionalProperties":false,"required":["id","name"],
                "properties":properties("id name")
            }}}),
            "projects.deletion_preview" => json!({"application/json":{"schema":{
                "type":"object","additionalProperties":false,"required":["id","name","counts","preview_token"],
                "properties":{"id":{"type":"string"},"name":{"type":"string"},"counts":project_counts(),
                    "preview_token":{"type":"string","minLength":1,
                        "description":"Opaque token bound to the project ID, exact name, memory IDs, revisions and graph versions."}}
            }}}),
            "projects.delete" => json!({"application/json":{"schema":{
                "type":"object","additionalProperties":false,"required":["id","deleted","counts"],
                "properties":{"id":{"type":"string"},"deleted":{"type":"boolean","const":true},"counts":project_counts()}
            }}}),
            "graph.overview" => json!({"application/json":{"schema":{
                "type":"object","required":["nodes","edges","next_cursor"],
                "description":"Shared and all project memories and their directed links. Either array may be empty. Follow next_cursor until null.",
                "properties":{
                    "nodes":{"type":"array","maxItems":500,"items":{
                        "type":"object","required":["id","title","kind","project_id","revision","status"],
                        "properties":properties("id title kind project_id revision status")
                    }},
                    "edges":{"type":"array","maxItems":2000,"items":{
                        "type":"object","required":["source","target","relation"],
                        "properties":properties("source target relation")
                    }},
                    "next_cursor":{"type":["string","null"],"minLength":1,"description":"Pass unchanged as cursor for the next page."}
                }
            }}}),
            "status" | "recall" | "search" => {
                let mut schema = json!({
                    "type":"object","required":["maintenance","capture","background_maintenance"],
                    "properties":{
                        "maintenance":{"type":"boolean","const":false,"description":"Agent review leases are retired."},
                        "capture":{"type":"boolean","const":true},
                        "background_maintenance":{"type":"boolean","const":true,"description":"The server supports owner-configured background review."}
                    }
                });
                if op == "search" {
                    schema = json!({"type":"object","properties":{},"required":[]});
                }
                if op == "status" {
                    for key in ["version", "api_version", "status", "actor"] {
                        schema["required"].as_array_mut().unwrap().push(json!(key));
                        schema["properties"][key] = json!({"type":"string"});
                    }
                } else {
                    schema["required"]
                        .as_array_mut()
                        .unwrap()
                        .push(json!("results"));
                    schema["properties"]["results"] = json!({"type":"array","items":{
                        "type":"object","required":["id","revision","title","snippet"],
                        "properties":properties("id revision title snippet references")
                    }});
                }
                json!({"application/json":{"schema":schema}})
            }
            "capture" => json!({"application/json":{"schema":{
                "type":"object","additionalProperties":false,"required":["saved","duplicates","ids","project_id"],
                "properties":{
                    "saved":{"type":"integer","minimum":0,"maximum":4},
                    "duplicates":{"type":"integer","minimum":0,"maximum":4},
                    "ids":{"type":"array","items":{"type":"string"},"maxItems":4,"description":"Newly created IDs in input order."},
                    "project_id":{"type":["string","null"]}
                }
            }}}),
            "overview" => {
                json!({"application/json":{"schema":{"$ref":"#/components/schemas/Overview"}}})
            }
            "settings.update" => {
                json!({"application/json":{"schema":{"$ref":"#/components/schemas/Settings"}}})
            }
            "maintenance.review" => {
                json!({"application/json":{"schema":{"type":"object","required":["candidates"],"properties":{
                    "candidates":{"type":"array","items":{"type":"object","required":["id","reason"],"properties":{"id":{"type":"string"},"reason":{"type":"string"},"other_id":{"type":"string"}}}},
                    "next_offset":{"type":"integer","minimum":0,"description":"Pass as offset for the next page. Omitted on the last page. Ordering is stable while data is unchanged."}
                }}}})
            }
            "maintenance.status" => {
                let mut fields = json!({
                    "enabled":{"type":"boolean"}, "paused":{"type":"boolean"},
                    "state":{"type":"string","enum":["disabled","idle","running","paused","unavailable","rate_limited"]},
                    "provider_host":{"type":["string","null"]}, "model":{"type":["string","null"]},
                    "last_error":{"type":["string","null"],"description":"While running, an error refers to an earlier attempt."}
                });
                for key in ["oldest_pending_at", "next_run_at", "last_success_at"] {
                    fields[key] = json!({"type":["string","null"],"format":"date-time"});
                }
                for key in [
                    "context_window",
                    "pending",
                    "links_created",
                    "updated",
                    "merged",
                    "archived",
                    "requests_today",
                    "daily_requests",
                    "input_tokens",
                    "output_tokens",
                    "average_context_tokens",
                    "peak_context_tokens",
                ] {
                    fields[key] = json!({"type":"integer","minimum":0});
                }
                let keys: Vec<_> = fields.as_object().unwrap().keys().cloned().collect();
                fields["last_error_detail"] = json!({
                    "type":["string","null"],
                    "enum":[null,"empty_content","truncated","refused","invalid_envelope","invalid_json","invalid_actions","response_too_large",
                        "outside_review","conflicting_actions","protected_change","unsafe_content","invalid_change","change_conflict"],
                    "description":"Optional local classification of invalid_provider_response or proposal_rejected. Never contains provider text."
                });
                json!({"application/json":{"schema":{"type":"object","required":keys,"properties":fields,
                    "description":"Owner-only queue and provider health. Requests and token statistics cover the current UTC day including connection tests and retries."}}})
            }
            "maintenance.merge" => {
                json!({"application/json":{"schema":{"type":"object","required":["preview","source","target","source_revision","target_revision"],"properties":{
                "preview":{"type":"boolean"},"preview_token":{"type":"string"},"content":{"type":"string"},
                "source":{"type":"string"},"target":{"type":"string"},"source_revision":{"type":"integer"},"target_revision":{"type":"integer"},
                "memory":{"$ref":"#/components/schemas/Memory"},"affected_edges":{"type":"integer"},"id":{"type":"string"}
            },"if":{"properties":{"preview":{"const":true}}},"then":{"required":["preview_token","content"]},"else":{"required":["id"]}}}})
            }
            "metrics" => json!({"text/plain":{"schema":{"type":"string"}}}),
            "memories.create" | "memories.get" | "memories.update" | "memories.restore"
            | "memories.archive" => {
                json!({"application/json":{"schema":{"$ref":"#/components/schemas/Memory"}}})
            }
            _ => json!({"application/json":{"schema":{"type":"object"}}}),
        };
        let mut item = json!({"operationId":format!("{}_{}",endpoint.method,op),"summary":summary,"parameters":params,"security":security,
            "responses":{"200":{"description":"OK","content":content},
                "default":{"description":"Error","content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"}}}}}});
        if !body.is_null() {
            item["requestBody"] = body;
        }
        if op == "memories.restore" {
            item["responses"]["409"] = json!({
                "description":"Restore conflict. For restore_project_missing the historical project was deleted. Explicitly set keep_current_project to true to restore into the current scope.",
                "content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"}}}
            });
        }
        if matches!(
            op,
            "projects.rename" | "projects.deletion_preview" | "projects.delete"
        ) {
            let mut errors = vec![
                ("400", "Invalid request or incorrect confirmation name."),
                ("401", "Authentication required."),
                ("403", "Owner access required."),
                ("404", "Unknown project ID."),
            ];
            if op == "projects.rename" {
                errors.push((
                    "409",
                    "The current name changed or the new name is already in use.",
                ));
                errors.push(("422", "Potential credentials detected."));
            } else if op == "projects.delete" {
                errors.push(("409", "A stale_preview requires a fresh preview. A conflict indicates incoming redirects from another scope."));
            }
            for (status, description) in errors {
                item["responses"][status] = json!({"description":description,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"}}}});
            }
        }
        if op == "capture" {
            for (status, description) in [
                ("400", "Invalid capture batch, scope or UUID header."),
                ("404", "Unknown project ID."),
                (
                    "409",
                    "This actor already used this key with different input.",
                ),
                ("413", "Capture request exceeds 128 KiB."),
                ("422", "Potential credentials detected."),
            ] {
                item["responses"][status] = json!({"description":description,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"}}}});
            }
        }
        if endpoint.maintenance_action().is_some() {
            for (status, description) in [
                ("403", "Owner access required."),
                ("409", "Maintenance is busy or paused."),
                ("429", "Daily quota reached or provider rate limited."),
                ("503", "Provider unavailable or maintenance disabled."),
            ] {
                item["responses"][status] = json!({"description":description,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"}}}});
            }
        }
        if op == "maintenance.merge" {
            for (status, description) in [
                ("400", "Invalid input or missing preview token on apply."),
                (
                    "412",
                    "Stale preview or revision. Request a fresh preview before applying.",
                ),
            ] {
                item["responses"][status] = json!({"description":description,"content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"}}}});
            }
        }
        if op == "export" {
            item["responses"]["200"]["description"] = json!(
                "Portable JSON archive up to 64 MiB including projects and relations. Use a SQLite backup for larger vaults."
            );
        }
        if endpoint.application_write() {
            item["responses"]["503"] = json!({
                "description":"Writes may be temporarily unavailable during reindexing.",
                "headers":{"Retry-After":{"description":"Suggested delay in seconds for reindexing","schema":{"type":"integer","example":RETRY_SECONDS}}},
                "content":{"application/json":{"schema":{"$ref":"#/components/schemas/Failure"},
                    "example":{"error":{"code":"reindexing","message":REINDEX_GUIDANCE}}}}
            });
        }
        doc["paths"][endpoint.path][endpoint.method.to_lowercase()] = item;
    }
    for path in ["/health", "/ready", "/api/1.0/health", "/api/1.0/ready"] {
        doc["paths"][path] = json!({"get":{"responses":{"200":{"description":"OK"}}}});
    }
    Json(doc)
}
