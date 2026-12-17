//! Native slash commands call the same gateway owners as RPC clients.
use super::native_commands::{
    Action, parse_goal_command, parse_loop_command, parse_subgoal_command,
};
use super::{LiveSession, Peer, RpcError, RpcResult, Shared, lock, new_id, optional_string};
use mercury_engine::settings::ProfileSettings;
use serde_json::{Value, json};
use std::sync::Arc;

fn reply(action: Action, args: &str, result: Value) -> Value {
    let output = match action {
        Action::Version => format!(
            "Mercury gateway {}",
            result["version"].as_str().unwrap_or_default()
        ),
        Action::New => format!(
            "Started {}",
            result["info"]["title"]
                .as_str()
                .unwrap_or("a new conversation")
        ),
        Action::Title if !args.is_empty() => format!("Title set to {args}"),
        Action::Title => result["title"].as_str().unwrap_or_default().into(),
        Action::Model if !args.is_empty() => format!(
            "Model set to {}",
            model_selection(args).map_or(args, |(model, _)| model)
        ),
        Action::Model => format!(
            "{} ({})",
            result["model"].as_str().unwrap_or_default(),
            result["provider"].as_str().unwrap_or_default()
        ),
        Action::ApprovalMode
        | Action::ApprovalManual
        | Action::ApprovalSmart
        | Action::ApprovalOff => {
            format!(
                "Approval mode is {}",
                result["approval_mode"].as_str().unwrap_or_default()
            )
        }
        Action::Approve => "Approval accepted".into(),
        Action::Deny => "Approval denied".into(),
        _ => result["output"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| serde_json::to_string_pretty(&result).unwrap_or_default()),
    };
    json!({"type":"exec", "output":output, "result":result})
}

fn model_selection(args: &str) -> Result<(&str, Option<&str>), RpcError> {
    let Some((offset, flag)) = args.match_indices("--provider").find(|(offset, flag)| {
        let before = &args[..*offset];
        let after = &args[offset + flag.len()..];
        (before.is_empty() || before.ends_with(char::is_whitespace))
            && (after.is_empty() || after.starts_with(char::is_whitespace))
    }) else {
        return Ok((args, None));
    };
    let model = args[..offset].trim_end();
    let provider = args[offset + flag.len()..].trim();
    if model.is_empty() || provider.starts_with("--") || provider.split_whitespace().count() != 1 {
        return Err(RpcError::invalid(
            "Use /model <model> [--provider <provider>]",
        ));
    }
    Ok((model, Some(provider)))
}

/// The loop, goal or subgoal command a native slash line names, with the note
/// a control verb owes the operator when it ignored trailing words.
fn loop_invocation(
    action: Action,
    args: &str,
) -> Option<Result<(super::session_loop::LoopCommand, Option<String>), String>> {
    match action {
        Action::Loop => Some(parse_loop_command(args).map(|command| (command, None))),
        Action::Goal => Some(parse_goal_command(args).map(|goal| (goal.command, goal.note))),
        Action::Subgoal => Some(parse_subgoal_command(args).map(|command| (command, None))),
        _ => None,
    }
}

/// Append the note a control verb owes the operator to its reply.
fn with_note(mut result: Value, note: Option<String>) -> Value {
    if let Some(note) = note {
        let output = result["output"].as_str().unwrap_or_default();
        result["output"] = json!(format!("{output}\n{note}"));
    }
    result
}

impl Shared {
    /// Run an inner dispatch on a dedicated large-stack thread. Polling
    /// it inline (`Box::pin(...).await`) stacks every nesting level
    /// (connection handler, slash.exec, this runner, inner dispatch) on
    /// the polling thread; in debug builds those frames are large enough
    /// to overflow small stacks (the Windows websocket test thread dies
    /// with STATUS_STACK_OVERFLOW inside the first nested dispatch).
    /// The dispatch future is not `Send`, so poll it on a dedicated thread
    /// with a larger stack. Use the gateway's runtime handle so that turn
    /// workers spawned during dispatch outlive the command thread.
    async fn dispatch_spawned(
        self: &Arc<Self>,
        method: &str,
        payload: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let this = Arc::clone(self);
        let method = method.to_owned();
        let payload = payload.clone();
        let peer = peer.clone();
        let runtime = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || -> RpcResult {
            let handle = std::thread::Builder::new()
                .name("slash-dispatch".into())
                .stack_size(16 * 1024 * 1024)
                .spawn(move || -> RpcResult {
                    runtime.block_on(async move { this.dispatch(&method, &payload, &peer).await })
                })
                .map_err(RpcError::internal)?;
            handle
                .join()
                .map_err(|_| RpcError::internal("inner dispatch thread panicked"))?
        })
        .await
        .map_err(RpcError::internal)?
    }

    pub(super) async fn run_native_command(
        self: &Arc<Self>,
        action: Action,
        args: &str,
        params: &Value,
        peer: &Peer,
        session: Option<Arc<LiveSession>>,
    ) -> RpcResult {
        let args = args.trim();
        if let Some(command) = loop_invocation(action, args) {
            let (command, note) = command.map_err(RpcError::invalid)?;
            let session =
                session.ok_or_else(|| RpcError::invalid("An attached conversation is required"))?;
            let result = self
                .control_session_loop(
                    session,
                    command,
                    optional_string(params, "request_id")?,
                    None,
                )
                .await?;
            return Ok(reply(action, args, with_note(result, note)));
        }
        if matches!(action, Action::Learn | Action::Refine) {
            let session =
                session.ok_or_else(|| RpcError::invalid("An attached conversation is required"))?;
            let result = self
                .draft_skill(
                    &session,
                    action == Action::Learn,
                    args,
                    optional_string(params, "request_id")?,
                )
                .await?;
            return Ok(reply(action, args, result));
        }
        let sid = session.as_ref().map(|s| lock(&s.summary).id.clone());
        let chat = || {
            sid.as_ref()
                .map(|id| json!({"session_id":id}))
                .ok_or_else(|| RpcError::invalid("An attached conversation is required"))
        };
        let request_id = || -> Result<String, RpcError> {
            Ok(optional_string(params, "request_id")?
                .map(str::to_owned)
                .unwrap_or_else(new_id))
        };
        let result = match action {
            Action::Help => {
                return Err(RpcError::unsupported(
                    "Help is handled by command discovery",
                ));
            }
            #[cfg(feature = "warlock")]
            Action::Warlock => {
                let topic = match args.trim() {
                    "" | "help" => "manual",
                    input => input.strip_prefix("help ").unwrap_or(input).trim(),
                };
                let result = mercury_engine::warlock_help(&json!({"topic":topic}));
                if let Some(message) = result["error"]["message"].as_str() {
                    return Err(RpcError::invalid(message));
                }
                let output = result["text"].as_str().map(str::to_owned)
                    .unwrap_or_else(|| serde_json::to_string_pretty(&result).unwrap_or_default());
                return Ok(json!({"type":"exec", "output":output}));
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
                        optional_string(params, "prompt_id")?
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
                            return Err(RpcError::invalid("Select a pending approval by ID"));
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
                self.dispatch_spawned("approval.respond", &payload, peer).await?
            }
            _ => {
                let (method, payload) = match action {
                    Action::New => (
                        "session.create",
                        json!({"title":if args.is_empty() { Value::Null } else { json!(args) }, "request_id":request_id()?}),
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
                        payload["submission_id"] = match optional_string(params, "submission_id")? {
                            Some(id) => json!(id),
                            None => json!(request_id()?),
                        };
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
                        payload["request_id"] = json!(request_id()?);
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
                        let model_change = action == Action::Model;
                        let named_request = optional_string(params, "request_id")?.is_some();
                        if named_request
                            && (params["expected_revision"].as_u64().is_none()
                                || model_change && params["expected_generation"].as_u64().is_none())
                        {
                            return Err(RpcError::invalid(
                                "Retriable edits require expected_revision and model edits also require expected_generation",
                            ));
                        }
                        let (operation, value) = if model_change {
                            let (model, flag) = model_selection(args)?;
                            let field = optional_string(params, "provider")?;
                            if let (Some(flag), Some(field)) = (flag, field)
                                && flag != field
                            {
                                return Err(RpcError::invalid("Select one model provider"));
                            }
                            ("model", json!({"model":model,"provider":flag.or(field)}))
                        } else {
                            ("rename", json!({"title":args}))
                        };
                        let revision = params.get("expected_revision").unwrap_or(&info["revision"]);
                        let generation =
                            params
                                .get("expected_generation")
                                .unwrap_or(if model_change {
                                    &info["execution_generation"]
                                } else {
                                    &Value::Null
                                });
                        let payload = json!({"session_id":sid,"operation":operation,"payload":value,
                            "request_id":request_id()?,"expected_revision":revision,"expected_generation":generation});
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
                self.dispatch_spawned(method, &payload, peer).await?
            }
        };
        Ok(reply(action, args, result))
    }
}
