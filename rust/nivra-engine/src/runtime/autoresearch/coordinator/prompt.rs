//! The autonomous research turn's prompt: the brief rendered as Markdown, with
//! the task first, then tonight's plan, then the facts as headed lists. The
//! model and the dashboard read prose, not a JSON dump.
use serde_json::Value;
use std::fmt::Write;

/// Brief keys that are written as their own sections, in this order, before
/// the remaining facts.
const LEAD: &[&str] = &[
    "kind",
    "instructions",
    "continuing_instructions",
    "night_plan",
    "executor_task",
    "continuing",
];

pub(crate) fn render(brief: &Value) -> String {
    let mut out = String::new();
    let continuing = brief["continuing"] == true;
    let title = match brief["kind"].as_str() {
        Some("autoresearch_plan") => "Night plan turn",
        Some("autoresearch_goal") if continuing => "Research goal turn, continuing",
        Some("autoresearch_goal") => "Research goal turn",
        Some("skill_review") => "Skill review turn",
        _ => "Research turn",
    };
    let _ = writeln!(out, "# {title}\n");
    if let Some(task) = brief["instructions"].as_str() {
        let _ = writeln!(out, "## Your task\n\n{}\n", task.trim());
    }
    if let Some(plan) = brief["night_plan"].as_object() {
        out.push_str("## Tonight's plan\n\n");
        if let Some(text) = plan.get("use").and_then(Value::as_str) {
            let _ = writeln!(out, "{text}\n");
        }
        if let Some(path) = plan.get("path").and_then(Value::as_str) {
            let _ = writeln!(out, "Plan file: `{path}`\n");
        }
        let ideas: Vec<&str> = plan
            .get("ideas")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !ideas.is_empty() {
            out.push_str("Idea files to read:\n\n");
            for idea in ideas {
                let _ = writeln!(out, "- `{idea}`");
            }
            out.push('\n');
        }
        if let Some(text) = plan.get("text").and_then(Value::as_str)
            && !continuing
        {
            let _ = writeln!(out, "### The plan\n\n{}\n", text.trim());
        }
    }
    if continuing {
        if let Some(text) = brief["continuing_instructions"].as_str() {
            let _ = writeln!(out, "## Where you are\n\n{}\n", text.trim());
        }
        let closed: Vec<&str> = brief["closed_families"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        if !closed.is_empty() {
            let _ = writeln!(
                out,
                "## Closed families\n\nThese families ended on repeated rejects and `evaluate` refuses them; build on a different mechanism: {}.\n",
                closed.join(", ")
            );
        }
        out.push_str("## Live status\n\n");
        if let Some(night) = brief["night"].as_str() {
            let _ = writeln!(out, "Night: `{night}`\n");
        }
        if let Some(quota) = brief["quota_left"].as_object() {
            out.push_str("Quota left tonight:\n");
            for (arena, left) in quota {
                let value = scalar(left).unwrap_or_else(|| left.to_string());
                let _ = writeln!(out, "- {arena}: {value}");
            }
            out.push('\n');
        }
        let ideas = brief["ideas"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        if ideas.is_empty() {
            out.push_str("Open directions: none remain. Record a new direction with `idea_record` or let the host re-plan.\n\n");
        } else {
            out.push_str("Open directions:\n");
            for idea in ideas {
                let mut parts = Vec::new();
                if let Some(id) = idea["idea_id"].as_i64() {
                    parts.push(format!("#{id}"));
                }
                for (key, label) in [
                    ("arena", "arena"),
                    ("family_hint", "family_hint"),
                    ("status", "status"),
                    ("max_variants", "max_variants"),
                ] {
                    if let Some(value) = scalar(&idea[key]) {
                        parts.push(format!("{label}: {value}"));
                    }
                }
                let _ = writeln!(out, "- {}", parts.join(" · "));
            }
            out.push('\n');
        }
        if brief["idle_goal_turns"].as_i64().unwrap_or(0) > 0 {
            out.push_str("## No progress\n\nThe previous research turn made no progress. Do not return another no-tool \"state unchanged\" or \"hold\" answer. Run an evaluation with `evaluate`, update or exhaust an idea with `idea_update`, or record a new direction with `idea_record`.\n\n");
        }
        return out;
    }
    if let Some(task) = brief["executor_task"].as_str() {
        let _ = writeln!(
            out,
            "## The research lane's standing task\n\nThe goal turns after you run this task with your plan.\n\n{}\n",
            task.trim()
        );
    }
    let Some(facts) = brief.as_object() else {
        return out;
    };
    let rest: Vec<_> = facts
        .iter()
        .filter(|(key, value)| !LEAD.contains(&key.as_str()) && !empty(value))
        .collect();
    if rest.is_empty() {
        return out;
    }
    out.push_str("## Context\n");
    for (key, value) in rest {
        let _ = writeln!(out, "\n### {}\n", label(key));
        block(&mut out, value, 0);
    }
    out
}

/// `trial_cap` reads as `Trial cap`.
fn label(key: &str) -> String {
    let mut text = key.replace('_', " ");
    if let Some(first) = text.get(..1) {
        let upper = first.to_uppercase();
        text.replace_range(..1, &upper);
    }
    text
}

fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.values().all(empty),
        _ => false,
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.contains('\n') => Some(text.clone()),
        Value::Bool(flag) => Some(if *flag { "yes" } else { "no" }.to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// One value as indented Markdown bullets. An object whose fields are all
/// one-line values fits on one line; anything deeper nests.
fn block(out: &mut String, value: &Value, depth: usize) {
    let pad = "  ".repeat(depth);
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter().filter(|(_, value)| !empty(value)) {
                match scalar(value) {
                    Some(text) => {
                        let _ = writeln!(out, "{pad}- {}: {text}", label(key));
                    }
                    None => {
                        let _ = writeln!(out, "{pad}- {}:", label(key));
                        block(out, value, depth + 1);
                    }
                }
            }
        }
        Value::Array(items) => {
            if let Some(texts) = items.iter().map(scalar).collect::<Option<Vec<_>>>() {
                let _ = writeln!(out, "{pad}- {}", texts.join(", "));
                return;
            }
            for item in items {
                match (scalar(item), inline(item)) {
                    (Some(text), _) | (None, Some(text)) => {
                        let _ = writeln!(out, "{pad}- {text}");
                    }
                    (None, None) => {
                        let _ = writeln!(out, "{pad}-");
                        block(out, item, depth + 1);
                    }
                }
            }
        }
        Value::String(text) => {
            let indent = if depth == 0 {
                String::new()
            } else {
                format!("{pad}  ")
            };
            for line in text.lines() {
                let _ = writeln!(out, "{indent}{line}");
            }
        }
        other => {
            if let Some(text) = scalar(other) {
                let _ = writeln!(out, "{pad}- {text}");
            }
        }
    }
}

/// An object of one-line values as `Key: value · Key: value`.
fn inline(value: &Value) -> Option<String> {
    let map = value.as_object()?;
    let parts = map
        .iter()
        .filter(|(_, value)| !empty(value))
        .map(|(key, value)| scalar(value).map(|text| format!("{}: {text}", label(key))))
        .collect::<Option<Vec<_>>>()?;
    Some(parts.join(" · "))
}
