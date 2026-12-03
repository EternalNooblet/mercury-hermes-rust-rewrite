//! Opaque Responses reasoning state. Persist the provider's exact reasoning
//! objects, and rebuild the rest of the assistant response from the transcript.
use super::{MAX_REPLY_BYTES, response_text};
use crate::history::ProviderContinuation;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const REASONING_ORDER: &str = "_responses_reasoning_order";

pub(crate) fn clear_replay(messages: &mut [Value]) {
    for message in messages {
        if let Some(fields) = message.as_object_mut() {
            fields.remove(REASONING_ORDER);
            fields.remove("reasoning_content");
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Part {
    Text,
    Call { id: String },
    Reasoning { item: Value },
}

pub(super) fn capture(scope: &str, output: Vec<Value>) -> Option<ProviderContinuation> {
    let mut parts = Vec::new();
    let mut bytes = 0;
    let mut has_text = false;
    for item in output {
        match item["type"].as_str() {
            Some("reasoning") => {
                if let Some(size) = reasoning_bytes(&item)
                    && size <= MAX_REPLY_BYTES - bytes
                {
                    bytes += size;
                    parts.push(Part::Reasoning { item });
                }
            }
            Some("message")
                if !has_text
                    && item["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(response_text)
                        .any(|text| !text.is_empty()) =>
            {
                has_text = true;
                parts.push(Part::Text);
            }
            Some("function_call") => {
                if let Some(id) = item["call_id"].as_str() {
                    parts.push(Part::Call { id: id.to_owned() });
                }
            }
            _ => {}
        }
    }
    (bytes > 0).then(|| ProviderContinuation {
        route: scope.to_owned(),
        reasoning_content: String::new(),
        parts,
    })
}

pub(super) fn attach(message: &mut Value, parts: &[Part]) {
    if !parts.is_empty() {
        message[REASONING_ORDER] = json!(parts);
    }
}

/// A proxy can change the upstream account behind the same client key. Retry
/// only a pre-stream rejection of the opaque items, keeping every text and tool item.
pub(super) fn discard_rejected_items(error: &anyhow::Error, body: &mut Value) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    if !message.starts_with("provider http 400")
        || !(message.contains("encrypted content") || message.contains("encrypted_content"))
        || ![
            "could not be verified",
            "could not decrypt",
            "did not match",
            "invalid encrypted",
        ]
        .iter()
        .any(|reason| message.contains(reason))
    {
        return false;
    }
    let Some(input) = body["input"].as_array_mut() else {
        return false;
    };
    let count = input.len();
    input.retain(|item| item["type"] != "reasoning");
    input.len() != count
}

fn reasoning_bytes(item: &Value) -> Option<usize> {
    let sealed = item["encrypted_content"].as_str()?;
    if item["type"] != "reasoning" || sealed.is_empty() || sealed.len() > MAX_REPLY_BYTES {
        return None;
    }
    Some(serde_json::to_vec(item).ok()?.len())
}

pub(super) fn append_assistant(input: &mut Vec<Value>, message: &Value) {
    let mut text = message["content"].as_str().filter(|text| !text.is_empty()).map(|text| {
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
    });
    let calls = message["tool_calls"].as_array().into_iter().flatten().map(|call| {
        json!({"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]})
    });
    let Some(order) = message[REASONING_ORDER].as_array() else {
        input.extend(text);
        input.extend(calls);
        return;
    };
    let mut calls = calls.collect::<Vec<_>>();
    let mut bytes = 0;
    for part in order {
        match part["kind"].as_str() {
            Some("text") => input.extend(text.take()),
            Some("call") => {
                if let Some(index) = calls.iter().position(|call| call["call_id"] == part["id"]) {
                    input.push(calls.remove(index));
                }
            }
            Some("reasoning") => {
                let item = &part["item"];
                if let Some(size) = reasoning_bytes(item)
                    && size <= MAX_REPLY_BYTES - bytes
                {
                    bytes += size;
                    input.push(item.clone());
                }
            }
            _ => {}
        }
    }
    input.extend(text);
    input.extend(calls);
}
