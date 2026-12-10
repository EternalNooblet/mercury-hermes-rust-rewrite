use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_channel::Sender;
use hermes_warlock_tools as plugin;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    Event, ToolCall, request_approval,
    settings::{ProfileSettings, WarlockSettings},
};

static WORKERS: Semaphore = Semaphore::const_new(4);

pub(super) fn refresh_catalog(
    mut snapshot: crate::history::PromptSnapshot,
    live: &crate::history::PromptSnapshot,
    credentials: &[String],
) -> crate::history::PromptSnapshot {
    const OWNER: &str = "native-warlock";
    let owned = |catalog: &crate::history::PromptSnapshot, name: &str| {
        catalog.owners.get(name).is_some_and(|owner| owner == OWNER)
    };
    snapshot.tools.retain(|spec| {
        spec["function"]["name"].as_str().is_none_or(|name| {
            !owned(live, name) && snapshot.owners.get(name).is_none_or(|owner| owner != OWNER)
        })
    });
    snapshot
        .owners
        .retain(|name, owner| owner != OWNER && !owned(live, name));
    crate::prompt_snapshot::add_tools(
        &mut snapshot,
        OWNER,
        live.tools
            .iter()
            .filter(|spec| {
                spec["function"]["name"]
                    .as_str()
                    .is_some_and(|name| owned(live, name))
                    && crate::prompt_snapshot::safe_tool_definition(spec, credentials)
            })
            .cloned(),
    );
    snapshot
}

pub(super) struct Turn {
    workspace: Option<Arc<plugin::Workspace>>,
    setup_error: Option<String>,
    settings: WarlockSettings,
}

impl Turn {
    pub(super) fn open(
        cached: &mut Option<Arc<plugin::Workspace>>,
        context: &crate::tools::Context,
        profile: &Path,
        settings: &ProfileSettings,
        interactive: bool,
    ) -> Option<Self> {
        let Some(selected) = settings
            .warlock
            .as_ref()
            .filter(|_| interactive && settings.warlock_available())
        else {
            *cached = None;
            return None;
        };
        let config = plugin::Configuration {
            bundle: selected.bundle.clone(),
            consumer_presets: selected.consumer_presets.clone(),
            embedding_endpoint: selected.embedding_endpoint.clone(),
        };
        let mut setup_error = None;
        if let Err(error) = context.verify_workspace() {
            *cached = None;
            setup_error = Some(error.to_string());
        } else if !cached
            .as_ref()
            .is_some_and(|ws| ws.matches(context.workspace_root(), &config))
        {
            let expected = selected.clone();
            let profile_path = profile.to_owned();
            match plugin::Workspace::open_with_access(
                context.workspace_root(),
                profile,
                config,
                move || {
                    ProfileSettings::load(&profile_path).is_ok_and(|settings| {
                        settings.warlock_available() && settings.warlock.as_ref() == Some(&expected)
                    })
                },
            ) {
                Ok(ready) => *cached = Some(ready),
                Err(error) => {
                    *cached = None;
                    setup_error = Some(error.to_string());
                }
            }
        }
        Some(Self {
            workspace: cached.clone(),
            setup_error,
            settings: selected.clone(),
        })
    }

    pub(super) fn allowed(&self, settings: &ProfileSettings) -> bool {
        settings.warlock_available() && settings.warlock.as_ref() == Some(&self.settings)
    }

    pub(super) async fn call(
        &self,
        call: &ToolCall,
        events: &Sender<Event>,
        context: &crate::tools::Context,
        profile: &Path,
        settings: &ProfileSettings,
        cancel: &CancellationToken,
    ) -> Result<(bool, Value)> {
        let args: Value = match serde_json::from_str(&call.arguments) {
            Ok(args) => args,
            Err(error) => {
                return Ok((
                    false,
                    json!({"error":{"code":"invalid_arguments","message":error.to_string()}}),
                ));
            }
        };
        if call.name == "warlock_help" {
            return Ok(match plugin::help(&args) {
                Ok(result) => (true, result),
                Err(error) => (false, error.value()),
            });
        }
        let Some(workspace) = &self.workspace else {
            if call.name == "warlock_status" && args.as_object().is_some_and(|args| args.is_empty())
            {
                return Ok((true, json!({"configured":false,"setup":self.setup_error})));
            }
            return Ok((
                false,
                json!({"error":{"code":"setup_required","message":self.setup_error}}),
            ));
        };
        let workspace = Arc::clone(workspace);
        let name = call.name.clone();
        let permit = WORKERS.acquire().await?;
        let prepared = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            workspace.prepare(&name, &args)
        })
        .await
        .context("Warlock validation worker stopped")?;
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Ok((false, error.value())),
        };
        if (prepared.approval().is_some() || settings.needs_approval(&call.name, false, false))
            && !request_approval(
                if let Some(review) = prepared.approval() {
                    ToolCall {
                        arguments: review.to_string(),
                        ..call.clone()
                    }
                } else {
                    call.clone()
                },
                events,
                settings.approval_timeout,
            )
            .await?
        {
            return Ok((
                false,
                json!({"error":{"code":"approval_required","message":"Warlock approval declined or expired."}}),
            ));
        }
        let permit = WORKERS.acquire().await?;
        let current = ProfileSettings::load(profile)?;
        if !self.allowed(&current) || context.verify_workspace().is_err() {
            return Ok((false, super::unavailable_tool()));
        }
        let context = context.clone();
        let profile = profile.to_owned();
        let authorization = self.settings.clone();
        let cancellation = cancel.clone();
        let output = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if cancellation.is_cancelled() {
                return (false, json!({"error":{"code":"cancelled","message":"Warlock cancelled before execution."}}));
            }
            if !ProfileSettings::load(&profile).is_ok_and(|live| live.warlock_available() && live.warlock.as_ref() == Some(&authorization))
                || context.verify_workspace().is_err()
            {
                return (false, super::unavailable_tool());
            }
            match prepared.execute(true) {
                Ok(value) => (true, plugin::bounded_result(value, current.tool_output_bytes.min(48_000))),
                Err(error) => (false, error.value()),
            }
        }).await.context("Warlock operation worker stopped")?;
        Ok(output)
    }
}

pub(super) fn skill_view(args: &Value) -> Option<Result<Value>> {
    let name = args["name"].as_str()?.strip_prefix("warlock:")?;
    Some((|| {
        let skill = plugin::skills()
            .iter()
            .find(|skill| skill.name == name)
            .context("Unknown Warlock skill")?;
        let offset = args["offset"].as_u64().unwrap_or(1);
        let limit = args["limit"].as_u64().unwrap_or(200);
        anyhow::ensure!(
            offset > 0 && (1..=2000).contains(&limit),
            "Invalid skill page"
        );
        let total = skill.document.lines().count() as u64;
        let mut page = String::new();
        let mut count = 0;
        for (index, line) in skill
            .document
            .lines()
            .enumerate()
            .skip(offset.saturating_sub(1) as usize)
            .take(limit as usize)
        {
            use std::fmt::Write;
            writeln!(page, "{}|{line}", index + 1)?;
            count += 1;
        }
        let next = offset.saturating_add(count);
        Ok(
            json!({"id":format!("warlock:{}", skill.name), "name":skill.name, "description":skill.description,
            "content":page, "offset":offset, "lines_returned":count, "total_lines":total,
            "next_offset":(next <= total).then_some(next), "truncated":next <= total}),
        )
    })())
}

pub(super) fn add_skills(value: &mut Value) {
    if let Some(skills) = value["skills"].as_array_mut() {
        skills.extend(plugin::skills().iter().map(|skill| {
            json!({
                "id":format!("warlock:{}",skill.name), "name":skill.name,
                "description":skill.description, "source":"warlock"
            })
        }));
    }
}
