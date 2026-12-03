//! Attach checked native memory packages to the actual provider request.

use super::{MemoryQuery, MemoryTool, safe_query};
use crate::{Config, context, memory_capture, privacy, provider::Provider, settings::ProfileSettings};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[derive(Clone)]
pub struct ContextProjection {
    pub result_id: String,
    pub content: String,
    pub delivered: bool,
}

pub struct ContextHandoff {
    pub operation: String,
    pub tools: Vec<MemoryTool>,
}

pub(crate) async fn memory_notice(
    backend: &Arc<dyn MemoryQuery>,
    prompt: &str,
    config: &Config,
) -> Option<String> {
    let prompt = safe_query(prompt, config).ok()?;
    let backend = Arc::clone(backend);
    let config = config.clone();
    let task = tokio::task::spawn_blocking(move || backend.context_notice(&prompt, &config));
    tokio::time::timeout(Duration::from_secs(7), task)
        .await
        .ok()?
        .ok()?
        .ok()?
}

pub(crate) async fn attach_context(
    backend: &Arc<dyn MemoryQuery>,
    messages: &mut [Value],
    advertised: &mut Vec<Value>,
    provider: &Provider,
    settings: &ProfileSettings,
) -> Option<ContextHandoff> {
    let config = provider.config();
    let placeholders = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            if message["role"] != "tool" {
                return None;
            }
            let data: Value = serde_json::from_str(message["content"].as_str()?).ok()?;
            let object = data.as_object()?;
            if object.len() != 1 {
                return None;
            }
            let id = object.get("memory_context_pending")?.as_str()?.to_owned();
            Some((id, index))
        })
        .collect::<BTreeMap<_, _>>();
    if placeholders.is_empty() {
        return None;
    }
    let ids = placeholders.keys().cloned().collect::<Vec<_>>();
    let query = Arc::clone(backend);
    let projected = tokio::task::spawn_blocking(move || query.context_projections(&ids))
        .await
        .ok()?
        .ok()?;
    let mut offered = Vec::new();
    for projection in projected {
        let Some(index) = placeholders.get(&projection.result_id).copied() else {
            continue;
        };
        if projection.content.len() > settings.tool_output_bytes
            || memory_capture::contains_inline_data(&projection.content)
            || config.contains_credential(&projection.content)
        {
            continue;
        }
        let mut message = messages[index].clone();
        message["content"] = Value::String(projection.content.clone());
        if settings.redact_secrets {
            privacy::redact_messages(std::slice::from_mut(&mut message));
            if message["content"].as_str() != Some(projection.content.as_str()) {
                continue;
            }
        }
        let previous = messages[index]["content"].clone();
        messages[index] = message;
        offered.push((index, previous, projection));
    }

    if offered.is_empty() {
        return None;
    }
    let mut projected_tools = advertised.clone();
    if !offered
        .iter()
        .all(|(_, _, projection)| projection.delivered)
    {
        for tool in MemoryTool::context_tools(true) {
            if !projected_tools
                .iter()
                .any(|existing| existing["function"]["name"] == tool.name())
            {
                projected_tools.push(tool.spec());
            }
        }
    }
    let size = context::estimate(messages, &projected_tools);
    let budget = context::budget(provider, size).await;
    context::shorten_tool_results(messages, &projected_tools, budget);
    let mut retained = Vec::new();
    for (index, previous, projection) in &offered {
        if messages[*index]["content"].as_str() != Some(projection.content.as_str()) {
            messages[*index]["content"] = previous.clone();
        } else if !projection.delivered {
            retained.push(projection.clone());
        }
    }
    if retained.is_empty() {
        return None;
    }

    let query = Arc::clone(backend);
    let preparation = tokio::task::spawn_blocking(move || query.prepare_context(&retained)).await;
    let Ok(Ok(prepared)) = preparation else {
        for (index, previous, projection) in offered {
            if !projection.delivered {
                messages[index]["content"] = previous;
            }
        }
        return None;
    };
    for tool in &prepared.tools {
        if !advertised
            .iter()
            .any(|existing| existing["function"]["name"] == tool.name())
        {
            advertised.push(tool.spec());
        }
    }
    Some(prepared)
}

pub(crate) async fn settle_context(
    backend: &Arc<dyn MemoryQuery>,
    prepared: &ContextHandoff,
    received: bool,
) {
    let query = Arc::clone(backend);
    let operation = prepared.operation.clone();
    // A failed owner write is recovered from the host's saved status. Core
    // checks exact access again at dispatch.
    let _ = tokio::task::spawn_blocking(move || query.settle_context(&operation, received)).await;
}
