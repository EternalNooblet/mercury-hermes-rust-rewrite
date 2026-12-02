//! Native slash commands call the same gateway owners as RPC clients.
use super::native_commands::Action;
use super::{LiveSession, Peer, RpcError, RpcResult, Shared, lock, new_id};
use hermes_engine::settings::ProfileSettings;
use serde_json::{Value, json};
use std::sync::Arc;

fn wrapped(result: Value) -> Value {
    let output = result["output"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| serde_json::to_string_pretty(&result).unwrap_or_default());
    json!({"type":"exec", "output":output, "result":result})
}

impl Shared {
    pub(super) async fn run_native_command(
        self: &Arc<Self>,
        action: Action,
        args: &str,
        params: &Value,
        peer: &Peer,
        session: Option<Arc<LiveSession>>,
    ) -> RpcResult {
        let args = args.trim();
        let sid = session.as_ref().map(|s| lock(&s.summary).id.clone());
        let chat = || {
            sid.as_ref()
                .map(|id| json!({"session_id":id}))
                .ok_or_else(|| RpcError::invalid("An attached conversation is required"))
        };
        let request_id = || {
            params["request_id"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(new_id)
        };
        let result = match action {
            Action::Help => {
                return Err(RpcError::unsupported(
                    "Help is handled by command discovery",
                ));
            }
            Action::Version => json!({"version":concat!(env!("CARGO_PKG_VERSION"), "-rust")}),
            Action::Cpa | Action::CpaQuota => {
                let text = if action == Action::CpaQuota {
                    format!("quota {args}")
                } else {
                    args.to_owned()
                };
                let output = self
                    .cpa_report(text.trim())
                    .await
                    .map_err(|e| RpcError::invalid(e.to_string()))?;
                return Ok(json!({"type":"exec", "output":output}));
            }
            Action::Identity => {
                return self
                    .identity_command(
                        session.ok_or_else(|| {
                            RpcError::invalid("An attached conversation is required")
                        })?,
                        peer,
                        args,
                    )
                    .await;
            }
            Action::ApprovalMode
            | Action::ApprovalManual
            | Action::ApprovalSmart
            | Action::ApprovalOff => {
                let root = self.library.root().to_owned();
                let mode = match action {
                    Action::ApprovalManual => Some("manual"),
                    Action::ApprovalSmart => Some("smart"),
                    Action::ApprovalOff => Some("off"),
                    _ => None,
                };
                let settings = tokio::task::spawn_blocking(move || {
                    if let Some(mode) = mode {
                        let mut patch = serde_json::Map::new();
                        patch.insert("approval_mode".into(), json!(mode));
                        ProfileSettings::update(&root, &patch)
                    } else {
                        ProfileSettings::load(&root)
                    }
                })
                .await
                .map_err(RpcError::internal)?
                .map_err(RpcError::internal)?;
                json!({"approval_mode":settings.approval_mode})
            }
            Action::Queue if args.is_empty() => {
                let s = session
                    .as_ref()
                    .ok_or_else(|| RpcError::invalid("An attached conversation is required"))?;
                let info = self.info(s);
                json!({"pending":info["pending"]})
            }
            Action::Title | Action::Model if args.is_empty() => {
                let s = session
                    .as_ref()
                    .ok_or_else(|| RpcError::invalid("An attached conversation is required"))?;
                let info = self.info(s);
                if action == Action::Title {
                    json!({"title":info["title"]})
                } else {
                    json!({"model":info["model"], "provider":info["provider"]})
                }
            }
            Action::Approve | Action::Deny => {
                let s = session
                    .as_ref()
                    .ok_or_else(|| RpcError::invalid("An attached conversation is required"))?;
                let (id, generation) = {
                    let view = lock(&s.view);
                    let selected = if args.is_empty() {
                        params["prompt_id"]
                            .as_str()
                            .or(params["approval_id"].as_str())
                    } else {
                        Some(args)
                    };
                    let id = if let Some(id) = selected {
                        id.to_owned()
                    } else {
                        let mut live = super::live_tool_approvals(&view.approvals);
                        let id = live
                            .next()
                            .map(|(id, _)| id.clone())
                            .ok_or_else(|| RpcError::invalid("No tool approval is pending"))?;
                        if live.next().is_some() {
                            return Err(RpcError::invalid(
                                "Select a pending approval with prompt_id",
                            ));
                        }
                        id
                    };
                    let approval = view
                        .approvals
                        .get(&id)
                        .ok_or_else(|| RpcError::invalid("No such pending approval"))?;
                    let generation = params["execution_generation"]
                        .as_u64()
                        .or_else(|| approval.payload["execution_generation"].as_u64())
                        .unwrap_or(view.generation);
                    (id, generation)
                };
                let payload = json!({"session_id":sid,"prompt_id":id,"execution_generation":generation,"choice":if action == Action::Approve {"once"} else {"deny"}});
                Box::pin(self.dispatch("approval.respond", &payload, peer)).await?
            }
            _ => {
                let (method, payload) = match action {
                    Action::New => (
                        "session.create",
                        json!({"title":if args.is_empty() { Value::Null } else { json!(args) }, "request_id":request_id()}),
                    ),
                    Action::Status => ("session.status", chat()?),
                    Action::Usage => ("session.usage", chat()?),
                    Action::Context => ("session.context_breakdown", chat()?),
                    Action::Archive => ("session.archive", chat()?),
                    Action::Compress => ("session.compress", chat()?),
                    Action::Config => ("config.show", json!({})),
                    Action::Tools => ("tools.list", json!({})),
                    Action::Toolsets => ("toolsets.list", json!({})),
                    Action::Queue => {
                        let mut payload = chat()?;
                        payload["text"] = json!(args);
                        payload["queued"] = json!(true);
                        payload["submission_id"] = json!(
                            params["submission_id"]
                                .as_str()
                                .unwrap_or_else(|| params["request_id"].as_str().unwrap_or(""))
                        );
                        if payload["submission_id"] == "" {
                            payload["submission_id"] = json!(new_id());
                        }
                        for key in [
                            "expected_instance_id",
                            "expected_revision",
                            "expected_generation",
                        ] {
                            if let Some(v) = params.get(key) {
                                payload[key] = v.clone();
                            }
                        }
                        ("prompt.submit", payload)
                    }
                    Action::Steer | Action::Stop => {
                        let s = session.as_ref().ok_or_else(|| {
                            RpcError::invalid("An attached conversation is required")
                        })?;
                        let info = self.info(s);
                        let mut payload = chat()?;
                        payload["execution_generation"] = params
                            .get("execution_generation")
                            .cloned()
                            .unwrap_or_else(|| info["execution_generation"].clone());
                        payload["request_id"] = json!(request_id());
                        if action == Action::Steer {
                            payload["text"] = json!(args);
                            ("session.steer", payload)
                        } else {
                            ("session.interrupt", payload)
                        }
                    }
                    Action::Title | Action::Model => {
                        let s = session.as_ref().ok_or_else(|| {
                            RpcError::invalid("An attached conversation is required")
                        })?;
                        let info = self.info(s);
                        let mut value = if action == Action::Title {
                            json!({"title":args})
                        } else {
                            json!({"model":args})
                        };
                        if action == Action::Model {
                            if let Some(provider) = params["provider"].as_str() {
                                value["provider"] = json!(provider);
                            }
                        }
                        let payload = json!({"session_id":sid,"operation":if action == Action::Title {"rename"} else {"model"},"payload":value,
                            "request_id":request_id(),"expected_revision":params.get("expected_revision").cloned().unwrap_or_else(|| info["revision"].clone()),
                            "expected_generation":params.get("expected_generation").cloned().unwrap_or_else(|| info["execution_generation"].clone())});
                        ("session.mutate", payload)
                    }
                    Action::CronList => ("cron.manage", json!({"action":"list"})),
                    Action::CronAdd => {
                        let (schedule, prompt) = args.split_once(" -- ").ok_or_else(|| {
                            RpcError::invalid("Use /cron add <schedule> -- <prompt>")
                        })?;
                        if schedule.trim().is_empty() || prompt.trim().is_empty() {
                            return Err(RpcError::invalid("Schedule and prompt are required"));
                        }
                        (
                            "cron.manage",
                            json!({"action":"create","schedule":schedule.trim(),"prompt":prompt.trim()}),
                        )
                    }
                    Action::CronRun
                    | Action::CronPause
                    | Action::CronResume
                    | Action::CronRemove => {
                        let op = match action {
                            Action::CronRun => "run",
                            Action::CronPause => "pause",
                            Action::CronResume => "resume",
                            _ => "remove",
                        };
                        ("cron.manage", json!({"action":op,"name":args}))
                    }
                    Action::RollbackList | Action::RollbackDiff | Action::RollbackRestore => {
                        let method = match action {
                            Action::RollbackList => "rollback.list",
                            Action::RollbackDiff => "rollback.diff",
                            _ => "rollback.restore",
                        };
                        let mut payload = chat()?;
                        if action != Action::RollbackList {
                            payload["hash"] = json!(args);
                        }
                        (method, payload)
                    }
                    _ => return Err(RpcError::unsupported("Unsupported native command")),
                };
                Box::pin(self.dispatch(method, &payload, peer)).await?
            }
        };
        Ok(wrapped(result))
    }
}
