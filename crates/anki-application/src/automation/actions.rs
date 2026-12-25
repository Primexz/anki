//! Validate an entire leased review before issuing canonical writes.
use crate::{Db, Memory, Status, decode, error::*, graph, maintenance, memory};
use anki_domain::{Importance, Kind, Relation};
use safety::{check_changes, edge_needs_change};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

mod markdown;
mod merge;
mod safety;

fn protected_change(message: &'static str) -> AppError {
    AppError::new(409, "protected_change", message)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Decision {
    Skip {},
    Update {
        source: String,
        content: String,
        title: Option<String>,
    },
    Archive {
        source: String,
    },
    Merge {
        source: String,
        target: String,
        content: Option<String>,
    },
    Link {
        source: String,
        target: String,
        relation: Relation,
    },
    Unlink {
        source: String,
        target: String,
        relation: Relation,
    },
}

fn parse_action(mut input: Value) -> Result<Decision> {
    let malformed = || invalid("Invalid maintenance action");
    let fields = input.as_object_mut().ok_or_else(malformed)?;
    // Reject explicit nulls and alternate enum encodings. Never copy free
    // text from the model's rationale into activity, receipts or errors.
    if !fields.values().all(Value::is_string) {
        return Err(malformed());
    }
    let reason = fields.remove("reason").ok_or_else(malformed)?;
    let reason = reason.as_str().ok_or_else(malformed)?;
    if reason.len() > 256 || reason.trim().is_empty() || reason.chars().any(char::is_control) {
        return Err(malformed());
    }
    anki_domain::check_review_text(reason)?;
    decode(input)
}

fn decisions(mut proposal: Value) -> Result<Vec<Decision>> {
    let malformed = || invalid("Expected an object with a nonempty actions array");
    let Some(fields) = proposal.as_object_mut().filter(|o| o.len() == 1) else {
        return Err(malformed());
    };
    let Some(Value::Array(actions)) = fields.remove("actions") else {
        return Err(malformed());
    };
    if actions.is_empty() {
        return Err(malformed());
    }
    actions.into_iter().map(parse_action).collect()
}

// Updates and distinct edges may share endpoints. A change to status or a
// merge owns the affected memory exclusively for the whole proposal.
#[derive(Default)]
struct Plan<'a> {
    exclusive: HashSet<&'a str>,
    shared: HashSet<&'a str>,
    edges: HashSet<(&'a str, &'a str, &'static str)>,
    updates: HashSet<&'a str>,
}

impl<'a> Plan<'a> {
    fn validate(actions: &'a [Decision], ids: &[String]) -> Result<Self> {
        let mut plan = Self::default();
        let overlap = || {
            AppError::new(
                409,
                "conflicting_actions",
                "Conflicting maintenance actions",
            )
        };
        for action in actions {
            match action {
                Decision::Skip {} => return Err(overlap()),
                Decision::Update { source, .. } => {
                    if !plan.updates.insert(source) {
                        return Err(overlap());
                    }
                    plan.shared.insert(source);
                }
                Decision::Archive { source } => {
                    if !plan.exclusive.insert(source) {
                        return Err(overlap());
                    }
                }
                Decision::Merge { source, target, .. } => {
                    if !plan.exclusive.insert(source) || !plan.exclusive.insert(target) {
                        return Err(overlap());
                    }
                }
                Decision::Unlink {
                    relation: Relation::Supersedes,
                    ..
                } => {
                    return Err(protected_change(
                        "Supersession reversal requires manual action",
                    ));
                }
                Decision::Link {
                    source,
                    target,
                    relation,
                }
                | Decision::Unlink {
                    source,
                    target,
                    relation,
                } => {
                    if source == target || !plan.edges.insert((source, target, relation.as_str())) {
                        return Err(overlap());
                    }
                    plan.shared.insert(source);
                    if *relation == Relation::Supersedes {
                        if !plan.exclusive.insert(target) {
                            return Err(overlap());
                        }
                    } else {
                        plan.shared.insert(target);
                    }
                }
            }
        }
        if !plan.exclusive.is_disjoint(&plan.shared) {
            return Err(overlap());
        }
        let assigned: HashSet<_> = ids.iter().map(String::as_str).collect();
        if assigned.len() != ids.len() {
            return Err(invalid("Repeated assignment"));
        }
        if !plan.shared.is_subset(&assigned) || !plan.exclusive.is_subset(&assigned) {
            return Err(AppError::new(
                400,
                "outside_review",
                "Memory outside review",
            ));
        }
        Ok(plan)
    }
}

// The resolver checked eligibility, scope, versions and leases for the
// whole cluster under this lock. Materialize only the action inputs.
async fn snapshots(db: &mut Db, plan: &Plan<'_>) -> Result<HashMap<String, Memory>> {
    let mut memories = HashMap::new();
    let mut scope = None;
    for &id in plan.shared.union(&plan.exclusive) {
        let m = memory::load(db, id, None).await?;
        if m.id != id
            || m.status != Status::Active
            || m.importance == Importance::Pinned
            || m.title.trim().is_empty()
            || m.content.trim().is_empty()
            || (m.project_id.is_none() && m.kind != Kind::Preference)
            || scope.get_or_insert_with(|| m.project_id.clone()) != &m.project_id
            || memory::redirect(db, id).await?.is_some()
        {
            return Err(conflict("Memory is ineligible for automatic maintenance"));
        }
        anki_domain::check_review_text(&m.title)?;
        anki_domain::check_review_text(&m.content)?;
        memories.insert(m.id.clone(), m);
    }
    Ok(memories)
}

pub(super) async fn apply_proposal(
    db: &mut Db,
    actor: &str,
    proposal: Value,
    ids: &[String],
    tickets: &super::background::Tickets,
) -> Result<Value> {
    let actions = decisions(proposal)?;
    let mut result = json!({"applied":0, "links_created":0, "updated":0, "merged":0, "archived":0});
    if matches!(actions.as_slice(), [Decision::Skip {}]) {
        return Ok(result);
    }
    let plan = Plan::validate(&actions, ids)?;
    if plan
        .shared
        .union(&plan.exclusive)
        .any(|id| tickets.newer.contains(*id))
    {
        return Err(stale());
    }
    // Supersession changes the target's status but relies on both notes.
    // Ordinary links remain reversible even with partial evidence.
    if plan
        .exclusive
        .union(&plan.updates)
        .any(|id| tickets.incomplete.contains(*id))
        || plan.edges.iter().any(|(source, _, relation)| {
            *relation == Relation::Supersedes.as_str() && tickets.incomplete.contains(*source)
        })
    {
        return Err(protected_change("Incomplete focus group"));
    }
    let memories = snapshots(db, &plan).await?;
    safety::check_references(db, ids, &actions, &memories).await?;
    safety::check_owner_changes(db, &plan).await?;
    let rewire = safety::Rewire {
        ids,
        exclusive: &plan.exclusive,
    };
    let mut changes = Vec::new();
    let mut edits = Vec::new();
    let mut merges = Vec::new();
    for action in &actions {
        match action {
            Decision::Skip {} => unreachable!(),
            Decision::Update {
                source,
                title,
                content,
            } => {
                let m = &memories[source];
                let mut next = m.clone();
                if let Some(title) = title {
                    next.title.clone_from(title);
                }
                // Leading indentation and final newlines are significant in Markdown.
                next.content.clone_from(content);
                if next.content != m.content {
                    next.summary.clear();
                }
                next.normalize()?;
                anki_domain::check_review_text(&next.title)?;
                anki_domain::check_review_text(&next.content)?;
                if next.title == m.title && next.content == m.content {
                    return Err(conflict("Update would leave memory unchanged"));
                }
                markdown::check(&[&m.content], &next.content)?;
                safety::check_edit(db, m, &next.title, &next.content).await?;
                check_changes(db, m, None, None).await?;
                edits.push((
                    "memories.update",
                    json!({
                        "id":m.id, "expected_revision":m.revision, "title":next.title,
                        "content":next.content, "summary":next.summary
                    }),
                ));
            }
            Decision::Archive { source } => {
                let m = &memories[source];
                check_changes(db, m, None, None).await?;
                edits.push((
                    "memories.archive",
                    json!({"id":m.id, "expected_revision":m.revision}),
                ));
            }
            Decision::Merge {
                source,
                target,
                content,
            } => {
                let (s, t) = (&memories[source], &memories[target]);
                merges.push(merge::prepare(db, actor, s, t, content.as_deref(), &rewire).await?);
            }
            Decision::Link {
                source,
                target,
                relation,
            }
            | Decision::Unlink {
                source,
                target,
                relation,
            } => {
                let (s, t) = (&memories[source], &memories[target]);
                let link = matches!(action, Decision::Link { .. });
                if !edge_needs_change(db, s, t, *relation, link).await? {
                    continue;
                }
                check_changes(db, s, Some(t), None).await?;
                let op = if link {
                    "relations.create"
                } else {
                    "relations.delete"
                };
                changes.push((
                    op,
                    decode(json!({
                        "source":s.id,"target":t.id,"relation":relation,
                        "source_revision":s.revision,"target_revision":t.revision
                    }))?,
                ));
            }
        }
    }

    // Graph changes check the original revisions. Write them before edits
    // to shared endpoints, regardless of the model's ordering.
    result["applied"] = json!(changes.len() + edits.len() + merges.len());
    result["updated"] = json!(plan.updates.len());
    result["archived"] = json!(edits.len() - plan.updates.len());
    result["links_created"] = json!(
        changes
            .iter()
            .filter(|(op, _)| *op == "relations.create")
            .count()
    );
    result["merged"] = json!(merges.len());
    for (op, change) in changes {
        graph::change(db, actor, op, change).await?;
    }
    for (op, patch) in edits {
        memory::mutate(db, actor, op, patch).await?;
    }
    for request in merges {
        maintenance::merge(db, actor, request).await?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
