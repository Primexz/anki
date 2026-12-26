//! Keep each result valid JSON, including when a budget cuts through a page.
use crate::input::Get;
use anki_domain::{
    budget::{excerpt, excerpt_match},
    markdown_section,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub fn select(value: &Value, fields: &[&str]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|&k| value.get(k).map(|v| (k.to_owned(), v.clone())))
            .collect(),
    )
}

pub fn receipt(value: &Value) -> Value {
    select(value, &["id", "revision", "status", "project_id"])
}

pub fn page(memory: &Value, get: &Get, cap: usize) -> Result<Value> {
    let offset = get.offset.unwrap_or_default();
    ensure!(
        offset == 0 || memory["id"] == get.id,
        "memory redirected, restart pagination with the resolved ID"
    );
    ensure!(
        get.revision.is_none_or(|rev| memory["revision"] == rev),
        "revision changed, restart pagination"
    );
    ensure!(
        !get.summary || get.section.is_none(),
        "choose either summary or section"
    );
    let field = if get.summary { "summary" } else { "content" };
    let mut text = memory[field].as_str().context("missing memory text")?;
    if let Some(name) = &get.section {
        text = markdown_section(text, name).context("heading not found")?;
    }
    let mut chars = text.chars();
    if offset > 0 {
        chars
            .nth(offset - 1)
            .context("offset exceeds text length")?;
    }
    let remaining = chars.as_str();
    let mut out = select(
        memory,
        &["id", "revision", "status", "kind", "title", "project_id"],
    );
    out[field] = json!("");
    out["next_offset"] = json!(null);
    if out.to_string().len() + 32 > cap {
        out = receipt(memory);
        out[field] = json!("");
        out["next_offset"] = json!(null);
    }
    let available = cap.saturating_sub(out.to_string().len() + 16);
    let (body, _) = json_prefix(remaining, available);
    if body.len() < remaining.len() {
        ensure!(!body.is_empty(), "increase budget");
        out["next_offset"] = json!(offset + body.chars().count());
    }
    out[field] = json!(body);
    Ok(out)
}

fn json_char_bytes(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\0'..='\u{1f}' => 6,
        _ => c.len_utf8(),
    }
}

// Budget the serialized bytes, preserving character boundaries and JSON escapes.
fn json_prefix(text: &str, available: usize) -> (&str, usize) {
    let mut used = 0;
    for (index, c) in text.char_indices() {
        let cost = json_char_bytes(c);
        if used + cost > available {
            return (&text[..index], used);
        }
        used += cost;
    }
    (text, used)
}

fn json_excerpt<'a>(text: &'a str, query: &str, room: usize) -> (&'a str, usize) {
    let query = query.trim();
    if query.is_empty() {
        return json_prefix(text, room);
    }
    let mut window = excerpt(text, query, room);
    let prefix = json_prefix(window, room);
    // Escapes can consume the space intended for the match. Discard
    // just enough leading context to keep it inside the encoded prefix.
    if prefix.0.len() < window.len()
        && let Some(found) = excerpt_match(window, query)
        && prefix.0.len() < found.end
    {
        let mut cost: usize = window[..found.end].chars().map(json_char_bytes).sum();
        for c in window[..found.start].chars() {
            if cost <= room {
                break;
            }
            cost -= json_char_bytes(c);
            window = &window[c.len_utf8()..];
        }
        return json_prefix(window, room);
    }
    prefix
}

fn fit_hit(row: &Value, available: usize, first: bool, query: &str) -> Option<Value> {
    let snippet = row["snippet"].as_str()?;
    let fit = |mut hit: Value| {
        hit["snippet"] = json!("");
        let room = available.checked_sub(hit.to_string().len())?;
        let (text, _) = json_excerpt(snippet, query, room);
        if text.is_empty() && !snippet.is_empty() {
            return None;
        }
        hit["snippet"] = json!(text);
        Some(hit)
    };
    // Full metadata may leave too little room for even one encoded character.
    fit(row.clone()).or_else(|| {
        if !first {
            return None;
        }
        fit(select(row, &["id", "revision", "title", "checkout"]))
            .or_else(|| fit(select(row, &["id", "revision", "checkout"])))
    })
}

pub fn scoped_search(mut value: Value, query: &str, limit: usize, cap: usize) -> Result<Value> {
    let requested = cap / 3;
    // Reserve the widest possible used count until the final JSON is known.
    let mut out = json!({
        "results": [], "has_more": value["has_more"] == true,
        "truncated": value["truncated"] == true,
        "budget": {"requested":requested, "used":requested, "estimated":true}
    });
    let mut room = cap.saturating_sub(out.to_string().len());
    let items = value["results"].as_array_mut().context("missing list")?;
    let mut rows = Vec::new();
    let mut snippets = Vec::new();
    // Match retrieval's 48-byte reserve per passage, charging encoded bytes.
    let mut reserve = 0;
    for (i, row) in items.iter_mut().take(limit).enumerate() {
        let text = row["snippet"].as_str().context("missing snippet")?;
        let size: usize = text.chars().map(json_char_bytes).sum();
        let overhead = row.to_string().len() - size + usize::from(i > 0);
        // A final passage can start with less than 48 bytes. Six covers
        // even a control character encoded as a JSON Unicode escape.
        if overhead + reserve + size.min(6) > room {
            if i == 0 {
                rows.push(fit_hit(row, room, true, query).context("first item exceeds budget")?);
                out["truncated"] = json!(true);
            }
            break;
        }
        reserve += size.min(48);
        room -= overhead;
        rows.push(row.take());
        snippets.push((size, i));
    }
    // Short passages return their unused share without changing rank order.
    snippets.sort_unstable();
    let count = snippets.len();
    for (n, (size, i)) in snippets.into_iter().enumerate() {
        let share = room / (count - n);
        if size <= share {
            room -= size;
            continue;
        }
        let text = rows[i]["snippet"].as_str().unwrap();
        let (window, cost) = json_excerpt(text, query, share);
        rows[i]["snippet"] = json!(window);
        room -= cost;
        out["truncated"] = json!(true);
    }
    if rows.len() < items.len() {
        out["has_more"] = json!(true);
        out["truncated"] = json!(true);
    }
    out["results"] = Value::Array(rows);
    // Changing the digit count of used can itself change the estimate.
    let base = out.to_string().len() - requested.to_string().len();
    let mut used = requested;
    loop {
        let next = (base + used.to_string().len()).div_ceil(3);
        if next == used {
            break;
        }
        used = next;
    }
    out["budget"]["used"] = json!(used);
    Ok(out)
}

pub fn list(value: &Value, key: &str, offset: usize, limit: usize, cap: usize) -> Result<Value> {
    let items = value[key].as_array().context("missing list")?;
    let mut out = select(value, &["has_more", "truncated", "budget"]);
    out[key] = json!([]);
    if key == "results" {
        // Reserve both flags even when an older server omitted them.
        out.as_object_mut()
            .unwrap()
            .entry("truncated")
            .or_insert(json!(false));
        out.as_object_mut()
            .unwrap()
            .entry("has_more")
            .or_insert(json!(false));
    }
    let mut available =
        cap.saturating_sub(out.to_string().len() + if key == "results" { 0 } else { 64 });
    let mut rows = Vec::new();
    // The server already applied the offset. Only charge for rows we emit.
    for row in items.iter().take(limit) {
        let comma = usize::from(!rows.is_empty());
        let cost = row.to_string().len() + comma;
        if cost > available {
            // Search budgets cover the rows. The MCP wrapper can push the
            // last hit over budget even when its explanation and ID fit.
            if key == "results"
                && let Some(hit) =
                    fit_hit(row, available.saturating_sub(comma), rows.is_empty(), "")
            {
                rows.push(hit);
                out["truncated"] = json!(true);
            }
            break;
        }
        rows.push(row.clone());
        available -= cost;
    }
    if rows.len() < items.len() {
        ensure!(
            !rows.is_empty(),
            "first item exceeds budget, increase budget or narrow filters"
        );
        out["truncated"] = json!(true);
        if key == "candidates" {
            out["next_offset"] = json!(offset.checked_add(rows.len()).context("offset overflow")?);
        } else {
            out["has_more"] = json!(true);
        }
    } else if key == "candidates"
        && let Some(next) = value["next_offset"].as_u64()
    {
        out["next_offset"] = json!(next);
    }
    out[key] = json!(rows);
    Ok(out)
}

pub fn graph(value: &Value, cap: usize) -> Result<Value> {
    let mut available = cap - 64;
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    let mut truncated = value["truncated"] == true;
    for node in value["nodes"].as_array().context("missing nodes")? {
        let node = select(node, &["id", "title", "kind", "project_id"]);
        let cost = node.to_string().len() + 1;
        if cost > available {
            truncated = true;
            break;
        }
        available -= cost;
        nodes.push(node);
    }
    for edge in value["edges"].as_array().context("missing edges")? {
        let cost = edge.to_string().len() + 1;
        if cost > available {
            truncated = true;
            break;
        }
        if ["source", "target"]
            .iter()
            .all(|k| nodes.iter().any(|n| n["id"] == edge[*k]))
        {
            edges.push(edge);
            available -= cost;
        } else {
            truncated = true;
        }
    }
    Ok(json!({"nodes":nodes,"edges":edges,"truncated":truncated}))
}
