//! Approve tools in model order and overlap only the HTTP calls to one eligible session.
use super::{
    Event, PromptSnapshot, ToolCall, denial_result, hosted_effects, plugin_hooks, request_approval,
    settings::ProfileSettings, unavailable_tool,
};
use crate::mcp::Mcp;
use anyhow::Result;
use async_channel::Sender;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::path::Path;

const IN_FLIGHT_LIMIT: usize = 8;

pub(super) struct Batch<'a> {
    server: usize,
    calls: Vec<(&'a ToolCall, &'a Value)>,
}

impl<'a> Batch<'a> {
    pub(super) fn select(
        calls: &'a [ToolCall],
        saved: &'a PromptSnapshot,
        live: &PromptSnapshot,
        servers: &[Mcp],
        profile: &Path,
    ) -> Option<Self> {
        let first = calls.first()?;
        let owner = saved.owners.get(&first.name)?;
        let server = servers
            .iter()
            .position(|server| server.owner() == Some(owner.as_str()))?;
        let connection = &servers[server];
        let settings = ProfileSettings::load(profile).ok()?;
        if !connection.supports_parallel(&settings) || !connection.current(profile, &settings) {
            return None;
        }
        let calls: Vec<_> = calls
            .iter()
            .map_while(|call| {
                let advertised = saved
                    .tools
                    .iter()
                    .find(|spec| spec["function"]["name"] == call.name)?;
                let live_spec = live
                    .tools
                    .iter()
                    .find(|spec| spec["function"]["name"] == call.name);
                (saved.owners.get(&call.name) == Some(owner)
                    && live.owners.get(&call.name) == Some(owner)
                    && live_spec == Some(advertised)
                    && settings.tool_enabled(&call.name)
                    && connection.matches_spec(&call.name, advertised))
                .then_some((call, advertised))
            })
            .collect();
        (calls.len() > 1).then_some(Self { server, calls })
    }

    pub(super) async fn run(
        self,
        servers: &mut [Mcp],
        settings: &ProfileSettings,
        profile: &Path,
        events: &Sender<Event>,
    ) -> Result<Vec<(bool, Value)>> {
        let mut approved = Vec::new();
        let mut results = vec![(false, unavailable_tool()); self.calls.len()];
        for (index, (call, spec)) in self.calls.into_iter().enumerate() {
            hosted_effects::check()?;
            if !ProfileSettings::load(profile).is_ok_and(|current| {
                current.tool_enabled(&call.name) && servers[self.server].current(profile, &current)
            }) {
                continue;
            }
            if let Some(message) = plugin_hooks::pre_tool_call(servers, call).await {
                results[index].1 = json!({"error":message});
                continue;
            }
            let Ok(args @ Value::Object(_)) = serde_json::from_str(&call.arguments) else {
                results[index].1 = json!({"error":"Tool arguments must be a JSON object"});
                continue;
            };
            if settings.needs_approval(&call.name, false, true)
                && !request_approval(call.clone(), events, settings.approval_timeout).await?
            {
                results[index].1 = denial_result();
                continue;
            }
            approved.push((index, call, spec, args));
        }
        let server = &mut servers[self.server];
        if approved.is_empty()
            || !ProfileSettings::load(profile)
                .is_ok_and(|current| server.current(profile, &current))
            || server.refresh_tools().await.is_err()
        {
            return Ok(results);
        }
        let Ok(current) = ProfileSettings::load(profile) else {
            return Ok(results);
        };
        if !server.current(profile, &current) {
            return Ok(results);
        }
        let parallel = server.supports_parallel(&current);
        let mut ready = Vec::new();
        for (index, call, spec, args) in approved {
            if !server.matches_spec(&call.name, spec)
                || !ProfileSettings::load(profile).is_ok_and(|current| {
                    current.tool_enabled(&call.name) && server.current(profile, &current)
                })
            {
                continue;
            }
            if parallel {
                ready.push((index, server.prepare_parallel(&call.name, args)?));
            } else {
                let _effect = hosted_effects::enter()?;
                results[index] = result(server.call(&call.name, &args).await.map(Some));
            }
        }

        let finished = stream::iter(
            ready
                .into_iter()
                .map(|(index, call)| async move { (index, result(call.run().await)) }),
        )
        .buffer_unordered(IN_FLIGHT_LIMIT);
        futures_util::pin_mut!(finished);
        while let Some((index, value)) = finished.next().await {
            results[index] = value;
        }
        Ok(results)
    }
}

fn result(value: Result<Option<Value>>) -> (bool, Value) {
    match value {
        Ok(Some(value)) => (true, value),
        Ok(None) => (false, unavailable_tool()),
        Err(error) => (true, json!({"error":format!("{error:#}")})),
    }
}
