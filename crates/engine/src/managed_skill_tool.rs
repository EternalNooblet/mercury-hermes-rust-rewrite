//! Engine adapter for the profile-owned managed skill library.
//!
//! The store is deliberately responsible for every mutation.  This adapter only
//! owns the model-facing schema, bounded presentation, and the bridge into the
//! existing `skills_list`/`skill_view` discovery surface.

use crate::managed_skills::{Operation, Store, ProposalSource, ProposalOrigin};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

const MAX_READ_LINES: usize = 2_000;
const MAX_READ_OFFSET: usize = 1_048_577;

pub(crate) fn spec() -> Value {
    let file = json!({"oneOf":[
        {"type":"object","additionalProperties":false,"properties":{"action":{"const":"put"},"path":{"type":"string"},"content":{"type":"string"}},"required":["action","path","content"]},
        {"type":"object","additionalProperties":false,"properties":{"action":{"const":"remove"},"path":{"type":"string"}},"required":["action","path"]}
    ]});
    let files = json!({"type":"array","items":file});
    let operations = json!({"type":"array","minItems":1,"items":{"oneOf":[
        {"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"action":{"const":"create"},"files":files.clone()},"required":["name","action","files"]},
        {"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"action":{"const":"edit"},"expected_revision":{"type":"integer","minimum":1},"files":files},"required":["name","action","expected_revision","files"]},
        {"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"action":{"const":"archive"},"expected_revision":{"type":"integer","minimum":1}},"required":["name","action","expected_revision"]},
        {"type":"object","additionalProperties":false,"properties":{"name":{"type":"string"},"action":{"const":"restore"},"expected_revision":{"type":"integer","minimum":1}},"required":["name","action","expected_revision"]}
    ]}});
    json!({"type":"function","function":{
        "name":"skill_manage",
        "description":"Manage profile-owned skills. list/read inspect managed skills (including archives). propose creates an immutable pending review; it never activates changes. Only use managed:<name> IDs with skill_view for approved active skills.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "action":{"type":"string","enum":["list","read","propose"]},
            "include_archived":{"type":"boolean","default":true},
            "name":{"type":"string","description":"Managed skill name for read."},
            "file_path":{"type":"string","description":"Optional supporting file path for read."},
            "offset":{"type":"integer","minimum":1,"maximum":1048577,"default":1},
            "limit":{"type":"integer","minimum":1,"maximum":2000,"default":160},
            "operations":operations
        },"required":["action"]}
    }})
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List {
        #[serde(default = "yes")]
        include_archived: bool,
    },
    Read {
        name: String,
        #[serde(default)]
        file_path: Option<String>,
        #[serde(default = "one")]
        offset: usize,
        #[serde(default = "default_page")]
        limit: usize,
        #[serde(default = "yes")]
        include_archived: bool,
    },
    Propose {
        operations: Vec<Operation>,
    },
}

fn yes() -> bool {
    true
}
fn one() -> usize {
    1
}
fn default_page() -> usize {
    160
}

/// Invoke the native managed-skill tool. Mutating operations only create a
/// pending review in `mercury.db`; a private operator must resolve it later.
pub(super) fn invoke(profile: &Path, args: &Value, session_id: Option<String>) -> Result<Value> {
    let request: Request =
        serde_json::from_value(args.clone()).context("Invalid skill_manage arguments")?;
    let store = Store::new(profile);
    match request {
        Request::List { include_archived } => Ok(json!({"skills": store.list(include_archived)?})),
        Request::Read {
            name,
            file_path,
            offset,
            limit,
            include_archived,
        } => {
            validate_page(offset, limit)?;
            let name = name.strip_prefix("managed:").unwrap_or(&name);
            let file = store.read(name, file_path.as_deref(), include_archived)?;
            Ok(file_value(
                file.skill,
                file.path,
                file.content,
                offset,
                limit,
            ))
        }
        Request::Propose { operations } => {
            ensure!(
                !operations.is_empty(),
                "operations must contain at least one change"
            );
            Ok(serde_json::to_value(store.propose_from(operations, ProposalSource { origin: ProposalOrigin::AgentAuthored, session_id })?)?)
        }
    }
}

/// Add active approved managed skills to the ordinary discovery result.
pub(super) fn merge(profile: &Path, name: &str, args: &Value, mut value: Value) -> Result<Value> {
    if name != "skills_list" {
        return Ok(value);
    }
    let category = args["category"].as_str();
    if category.is_some_and(|category| !category.eq_ignore_ascii_case("managed")) {
        return Ok(value);
    }
    let rows = value["skills"]
        .as_array_mut()
        .context("Invalid skills list")?;
    for skill in Store::new(profile).list(false)? {
        rows.push(json!({
            "id": format!("managed:{}", skill.name),
            "name": skill.name,
            "category": "managed",
            "description": skill.description,
            "revision": skill.revision,
            "files": skill.files,
        }));
    }
    Ok(value)
}

/// Read an approved active managed skill through the same `skill_view` path
/// used for workspace and catalog skills. Archived revisions intentionally do
/// not enter ordinary agent discovery.
pub(super) fn read(profile: &Path, args: &Value) -> Result<Value> {
    let requested = args["name"]
        .as_str()
        .context("skill_view requires a skill name")?;
    let name = requested
        .strip_prefix("managed:")
        .context("Not a managed skill ID")?;
    let offset = args["offset"].as_u64().unwrap_or(1) as usize;
    let limit = args["limit"].as_u64().unwrap_or(160) as usize;
    validate_page(offset, limit)?;
    let file_path = args["file_path"].as_str();
    let file = Store::new(profile).read(name, file_path, false)?;
    Ok(file_value(
        file.skill,
        file.path,
        file.content,
        offset,
        limit,
    ))
}

/// Read an approved skill named without its `managed:` prefix, once neither the
/// workspace nor the installed catalog has a skill of that name.
pub(super) fn read_by_name(profile: &Path, args: &Value) -> Option<Result<Value>> {
    let name = args["name"].as_str().filter(|name| !name.contains(':'))?;
    let active = Store::new(profile).list(false).ok()?;
    active.iter().any(|skill| skill.name == name).then(|| {
        let mut args = args.clone();
        args["name"] = json!(format!("managed:{name}"));
        read(profile, &args)
    })
}

fn validate_page(offset: usize, limit: usize) -> Result<()> {
    ensure!(
        (1..=MAX_READ_OFFSET).contains(&offset),
        "offset must be a 1-indexed line number no greater than {MAX_READ_OFFSET}"
    );
    ensure!(
        (1..=MAX_READ_LINES).contains(&limit),
        "limit must be between 1 and {MAX_READ_LINES}"
    );
    Ok(())
}

fn file_value(
    skill: crate::managed_skills::SkillSummary,
    path: String,
    content: String,
    offset: usize,
    limit: usize,
) -> Value {
    let summary = serde_json::to_value(&skill).unwrap_or(Value::Null);
    let lines: Vec<_> = content.split_inclusive('\n').collect();
    let total_lines = lines.len();
    let start = offset.saturating_sub(1).min(total_lines);
    let end = start.saturating_add(limit).min(total_lines);
    let mut numbered = String::new();
    for (index, line) in lines[start..end].iter().enumerate() {
        let plain = line.strip_suffix('\n').unwrap_or(line);
        let plain = plain.strip_suffix('\r').unwrap_or(plain);
        numbered.push_str(&format!("{}|{}\n", start + index + 1, plain));
    }
    let managed_path = format!("managed:{}/{}", skill.name, path);
    let linked_files: Vec<_> = skill
        .files
        .iter()
        .filter(|file| file.as_str() != "SKILL.md")
        .cloned()
        .collect();
    json!({
        "id": format!("managed:{}", skill.name),
        "name": skill.name,
        "skill": summary,
        "path": managed_path,
        "content": numbered,
        "offset": offset,
        "lines_returned": end.saturating_sub(start),
        "total_lines": total_lines,
        "next_offset": (end < total_lines).then_some(end + 1),
        "truncated": end < total_lines,
        "revision": skill.revision,
        "description": skill.description,
        "archived": skill.archived,
        "protected": skill.protected,
        "files": skill.files,
        "linked_files": linked_files,
        "linked_files_truncated": false,
    })
}
