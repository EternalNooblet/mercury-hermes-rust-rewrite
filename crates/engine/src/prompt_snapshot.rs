use crate::history::PromptSnapshot;
use serde_json::Value;
use std::path::Path;

pub(crate) fn identity(parts: &[&str]) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        digest.update(&(part.len() as u64).to_le_bytes());
        digest.update(part.as_bytes());
    }
    digest.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn scope(directory: &Path, profile: &Path, surface: &str) -> String {
    let profile = profile.canonicalize().unwrap_or_else(|_| profile.to_owned());
    let (owner, _) = crate::db::place(directory);
    let owner = owner.canonicalize().unwrap_or(owner);
    if profile == owner {
        format!("owner/{surface}")
    } else if let Ok(relative) = profile.strip_prefix(&owner) {
        let relative = relative.iter().map(|component| component.to_string_lossy()).collect::<Vec<_>>().join("/");
        format!("{}/{surface}", identity(&[&relative]))
    } else {
        format!("{}/{surface}", identity(&[&profile.to_string_lossy()]))
    }
}

pub(crate) fn safe_tool_definition(spec: &Value, credentials: &[String]) -> bool {
    match spec {
        Value::String(text) => !crate::privacy::contains_secret(text)
            && !credentials.iter().any(|key| !key.is_empty() && text.contains(key)),
        Value::Object(fields) => fields.iter().all(|(key, value)| {
            !credentials.iter().any(|secret| !secret.is_empty() && key.contains(secret))
                && safe_tool_definition(value, credentials)
        }),
        Value::Array(items) => items.iter().all(|item| safe_tool_definition(item, credentials)),
        _ => true,
    }
}

pub(crate) fn add_tools(
    snapshot: &mut PromptSnapshot,
    owner: &str,
    tools: impl IntoIterator<Item = Value>,
) {
    for spec in tools {
        if let Some(name) = spec["function"]["name"].as_str()
            && !snapshot.owners.contains_key(name)
        {
            snapshot.owners.insert(name.to_owned(), owner.to_owned());
            snapshot.tools.push(spec);
        }
    }
}
