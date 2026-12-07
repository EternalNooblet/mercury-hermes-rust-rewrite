use super::{ChildGrant, DelegationControls, Progress, now, run_child, validate_tasks};
use crate::{CancellationToken, Config, ConversationWriter, Event, models::GenerationOptions};
use anyhow::{Result, ensure};
use async_channel::Sender;
use serde_json::{Value, json};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

pub(crate) struct Parent {
    pub config: Config,
    pub options: GenerationOptions,
    pub wire: Option<crate::cliproxyapi::Wire>,
    pub profile: PathBuf,
    pub workspace: PathBuf,
    pub native_enrolled: bool,
    pub processes: Option<crate::processes::Terminals>,
    pub runtime: Arc<crate::plugins::PluginRuntime>,
    pub controls: DelegationControls,
    /// Keep the conversation lock while its child ledger is being updated.
    pub writer: Arc<ConversationWriter>,
    pub settings: crate::settings::ProfileSettings,
    pub grant: Option<ChildGrant>,
    pub unattended: bool,
}

pub(super) struct Child {
    pub goal: String,
    pub context: String,
    pub grant: ChildGrant,
    role_config: super::DelegationRole,
    pub target: Option<crate::fallback::FallbackProvider>,
}

/// The boxed future breaks the recursion through child turns.
pub(crate) fn delegate(
    args: Value,
    parent: Parent,
    events: Sender<Event>,
    cancel: CancellationToken,
) -> Pin<Box<dyn Future<Output = Value> + Send>> {
    Box::pin(async move {
        run(args, parent, events, cancel)
            .await
            .unwrap_or_else(|error| json!({"error":format!("{error:#}")}))
    })
}

pub fn outcome(progress: &Progress) -> Value {
    json!({"id":progress.id,"delegation_id":progress.delegation_id,"task_index":progress.task_index,
        "task_count":progress.task_count,"goal":progress.goal,"status":progress.status,
        "summary":progress.summary,"tool_calls":progress.tool_count,"model":progress.model,
        "role":progress.role,"route":progress.route,"background":progress.background,
        "started_at":progress.started_at,"updated_at":progress.updated_at})
}

async fn run(
    args: Value,
    parent: Parent,
    events: Sender<Event>,
    cancel: CancellationToken,
) -> Result<Value> {
    let id = optional_str(&args, "id")?;
    match optional_str(&args, "action")?.unwrap_or("start") {
        "status" => {
            return Ok(
                json!({"results": parent.controls.list(id).iter().map(outcome).collect::<Vec<_>>()}),
            );
        }
        "cancel" => {
            let id = id
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Specify a delegation or task ID"))?;
            return Ok(json!({"cancelled":parent.controls.cancel(Some(id))?,
                "results":parent.controls.list(Some(id)).iter().map(outcome).collect::<Vec<_>>()}));
        }
        "start" => {}
        _ => anyhow::bail!("Unknown delegation action"),
    }
    let tasks = match validate_tasks(&args) {
        Ok(tasks) => tasks,
        Err(error) => return Ok(error),
    };
    let background = match args.get("background") {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("Background must be true or false"))?,
        None => false,
    };
    ensure!(
        !background || (!parent.unattended && crate::hosted_effects::expires_at_ms().is_none()),
        "Background delegation requires an attended native conversation"
    );
    use ring::rand::{SecureRandom, SystemRandom};
    let mut random = [0; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| anyhow::anyhow!("Could not allocate a delegation ID"))?;
    let delegation: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let count = tasks.len();
    let mut children = Vec::with_capacity(count);
    let mut progress = Vec::with_capacity(count);
    let policy = &parent.settings.delegation;
    for (index, (goal, context)) in tasks.into_iter().enumerate() {
        let input = &args["tasks"][index];
        let role = optional_str(input, "role")?.unwrap_or_else(|| {
            parent
                .grant
                .as_ref()
                .map_or(policy.default_role.as_str(), |grant| grant.role.as_str())
        });
        let configured = policy
            .role(role)
            .ok_or_else(|| anyhow::anyhow!("Unknown delegation role {role}"))?;
        let grant = ChildGrant::child(
            role,
            configured.clone(),
            &parent.settings,
            parent.grant.as_ref(),
            background,
        )?;
        let route = optional_str(input, "route")?.unwrap_or("parent");
        ensure!(
            grant.limits.routes.contains(route),
            "Route {route} is unavailable to role {role}"
        );
        let target = if route == "parent" {
            None
        } else {
            Some(
                policy
                    .routes
                    .get(route)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("Unknown delegation route {route}"))?,
            )
        };
        let model = target
            .as_ref()
            .map_or(&parent.config.model, |target| &target.model);
        let id = format!("{delegation}-{index}");
        progress.push(Progress {
            id: id.clone(),
            delegation_id: delegation.clone(),
            goal: goal.clone(),
            status: "queued".into(),
            task_index: index,
            task_count: count,
            started_at: now(),
            updated_at: now(),
            session_dir: parent.profile.join("subagents").join(id),
            model: model.clone(),
            role: role.into(),
            route: route.into(),
            background,
            ..Default::default()
        });
        children.push(Child {
            goal,
            context,
            grant,
            role_config: configured,
            target,
        });
    }

    ensure!(!cancel.is_cancelled(), "The parent turn was cancelled");
    let live = if background {
        CancellationToken::new()
    } else {
        cancel
    };
    let tokens = parent.controls.enqueue(&progress, &live)?;
    let jobs: Vec<_> = children
        .into_iter()
        .zip(progress.iter().cloned())
        .zip(tokens)
        .map(|((child, row), cancel)| {
            (
                child,
                Completion {
                    controls: parent.controls.clone(),
                    cancel,
                    progress: Some(row),
                },
            )
        })
        .collect();
    for row in &progress {
        let _ = events.send(Event::Subagent(row.clone())).await;
    }
    let results = if background {
        tokio::spawn(run_children(parent, jobs, None));
        progress
    } else {
        run_children(parent, jobs, Some(events)).await
    };
    Ok(
        json!({"delegation_id":delegation,"results":results.iter().map(outcome).collect::<Vec<_>>() }),
    )
}

fn optional_str<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>> {
    input
        .get(key)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Delegation {key} must be a string"))
        })
        .transpose()
}

struct Completion {
    controls: DelegationControls,
    cancel: CancellationToken,
    progress: Option<Progress>,
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(progress) = self.progress.take() {
            self.cancel.cancel();
            let mut interrupted = progress;
            interrupted.status = "interrupted".into();
            interrupted.summary = Some("The parent stopped waiting for this child.".into());
            if let Err(error) = self.controls.finish(interrupted) {
                eprintln!("Could not save an interrupted delegation: {error:#}");
            }
        }
    }
}

async fn run_children(
    parent: Parent,
    jobs: Vec<(Child, Completion)>,
    events: Option<Sender<Event>>,
) -> Vec<Progress> {
    let _writer = parent.writer.clone();
    let parent = &parent;
    let events = events.as_ref();
    let jobs = jobs.into_iter().map(|(child, mut completion)| async move {
        let mut progress = completion
            .progress
            .as_ref()
            .expect("delegation task exists")
            .clone();
        let ready = if crate::hosted_effects::check().is_ok() {
            completion
                .controls
                .start(
                    &mut progress,
                    child.grant.limits.max_concurrent,
                    &completion.cancel,
                )
                .await
        } else {
            Ok(false)
        };
        match ready {
            Ok(true) => match crate::settings::ProfileSettings::load(&parent.profile) {
                Ok(settings)
                    if settings.delegation.role(&progress.role).as_ref()
                        == Some(&child.role_config)
                        && settings.delegation.routes.get(&progress.route)
                            == child.target.as_ref() =>
                {
                    run_child(
                        child,
                        &mut progress,
                        parent,
                        events,
                        completion.cancel.clone(),
                    )
                    .await
                }
                _ => {
                    progress.status = "failed".into();
                    progress.summary = Some(
                        "The delegation role or route changed before this child started.".into(),
                    );
                }
            },
            Ok(false) => progress.status = "interrupted".into(),
            Err(error) => {
                progress.status = "failed".into();
                progress.summary = Some(format!("{error:#}"));
            }
        }
        if let Some(summary) = progress.summary.take() {
            progress.summary = Some(parent.settings.bound_tool_result(summary));
        }
        completion.progress = None;
        match completion.controls.finish(progress.clone()) {
            Ok(settled) => progress = settled,
            Err(error) => {
                progress.status = "failed".into();
                progress.summary = Some(format!("{error:#}"));
            }
        }
        if let Some(events) = events {
            let _ = events.send(Event::Subagent(progress.clone())).await;
        }
        progress
    });
    futures_util::future::join_all(jobs).await
}
