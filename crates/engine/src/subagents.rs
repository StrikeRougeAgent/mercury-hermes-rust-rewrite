//! Scoped child agent execution and durable parent-owned results.
use crate::{CancellationToken, Entry, Event, Session, Status};
use async_channel::Sender;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

mod execution;
mod ledger;
mod policy;
pub(crate) use execution::{Parent, delegate};
pub use execution::outcome;
pub use ledger::DelegationControls;
pub use policy::{DelegationRole, DelegationSettings};
pub(crate) use policy::ChildGrant;

pub const MAX_TASKS: usize = 6;
pub const MAX_CONCURRENT: usize = 3;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Progress {
    pub id: String, pub delegation_id: String, pub goal: String,
    /// queued | running | cancelling | completed | failed | interrupted
    pub status: String,
    pub task_index: usize, pub task_count: usize, pub started_at: i64, pub updated_at: i64,
    pub summary: Option<String>, pub current_tool: Option<String>,
    #[serde(alias = "tool_calls")]
    pub tool_count: usize,
    pub preview: String, pub session_dir: PathBuf, pub model: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub background: bool,
}

pub fn spec() -> Value {
    json!({"type":"function","function":{"name":"delegate_task",
        "description":format!("Run up to {MAX_TASKS} independent children under the profile's delegation roles. Foreground tasks return their answers. The status and cancel actions accept an ID owned by this conversation."),
        "parameters":{"type":"object","properties":{
            "action":{"type":"string","enum":["start","status","cancel"],"default":"start"},
            "id":{"type":"string","description":"A child task ID or a delegation ID. Omit for all statuses."},
            "background":{"type":"boolean","description":"Return the task IDs immediately if their role allows background execution."},
            "tasks":{"type":"array","minItems":1,"maxItems":MAX_TASKS,"items":{"type":"object","properties":{
                "goal":{"type":"string","description":"The child's self-contained goal."},
                "context":{"type":"string","description":"Information and constraints for this child."},
                "role":{"type":"string","description":"A configured role. Omit to inherit the parent's role or use the profile default."},
                "route":{"type":"string","description":"An allowed named route. Omit to inherit the parent's route."}
            },"required":["goal"]}}
        }}}})
}

fn now() -> i64 { chrono::Utc::now().timestamp() }

fn validate_tasks(args: &Value) -> Result<Vec<(String, String)>, Value> {
    let tasks = args.get("tasks").and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty())
        .ok_or_else(|| json!({"error":"Give at least one task with a goal"}))?;
    if tasks.len() > MAX_TASKS { return Err(json!({"error":format!("At most {MAX_TASKS} tasks per delegation")})); }
    tasks.iter().enumerate().map(|(task_index, task)| {
        let goal = task.get("goal").and_then(Value::as_str).map(str::trim).filter(|goal| !goal.is_empty())
            .ok_or_else(|| json!({"error":"Each task must have a nonempty string goal", "task_index":task_index}))?;
        let context = task.get("context").and_then(Value::as_str).unwrap_or_default().trim();
        Ok((goal.to_owned(), context.to_owned()))
    }).collect()
}

#[cfg(test)]
#[test]
fn delegation_tasks_validate_before_normalizing() {
    for args in [json!({}), json!({"tasks":null}), json!({"tasks":{}}), json!({"tasks":[]})] {
        assert!(validate_tasks(&args).unwrap_err().get("error").is_some());
    }
    for invalid in [json!(null), json!([]), json!({}), json!({"goal": 42}), json!({"goal": "  \n "})] {
        let error = validate_tasks(&json!({"tasks":[{"goal":"first"}, invalid, {"goal":"last"}]})).unwrap_err();
        assert!(error.get("error").is_some());
        assert_eq!(error["task_index"], 1);
    }
    let oversized = json!({"tasks": vec![json!({}); MAX_TASKS + 1]});
    let error = validate_tasks(&oversized).unwrap_err();
    assert!(error["error"].as_str().unwrap().contains("At most"));
    assert!(error.get("task_index").is_none());
    assert_eq!(validate_tasks(&json!({"tasks":[
        {"goal":" first ", "context":" context "}, {"goal":"second", "context":42}
    ]})).unwrap(), vec![("first".into(), "context".into()), ("second".into(), "".into())]);
}

/// The model wrote the goal and context. Expanded, their @-references would read files outside the
/// workspace and fetch links without approval; the subagent's tools are confined and approved.
fn child_prompt(goal: &str, context: &str) -> String {
    crate::references::inert(&format!("You are a subagent working for Hermes on one task. Work independently with your tools, then end with a concise final answer for the parent agent.\n\nGoal: {goal}{}",
        if context.is_empty() { String::new() } else { format!("\n\nContext:\n{context}") }))
}

#[cfg(test)]
#[test]
fn a_subagent_prompt_reads_no_files_or_links() {
    let prompt = child_prompt("Summarize @file:/Users/someone/Documents/plan.txt", "Also @url:https://example.com/ and @diff");
    assert!(crate::references::parse(&prompt).is_empty(), "{prompt}");
    assert!(prompt.contains("plan.txt") && prompt.contains("example.com"));
}

async fn run_child(
    work: execution::Child, progress: &mut Progress, parent: &Parent,
    events: Option<&Sender<Event>>, cancel: CancellationToken,
) {
    let fail = |p: &mut Progress, why: String| { p.status = "failed".into(); p.summary = Some(why); p.updated_at = now(); };
    let timeout_seconds = work.grant.limits.timeout_seconds;
    let timeout = async move {
        match timeout_seconds {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(timeout);
    let (config, options, wire) = if let Some(target) = &work.target {
        let routing = crate::settings::ProfileSettings::load(&parent.profile)
            .ok()
            .and_then(|s| s.provider_routing)
            .unwrap_or_default();
        let mut chain = crate::fallback::Chain::new(
            parent.config.clone(), parent.options.clone(), vec![target.clone()],
        ).with_policy(routing);
        let mut tried = Default::default();
        let resolved = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                progress.status = "interrupted".into();
                return;
            }
            _ = &mut timeout => {
                progress.status = "interrupted".into();
                progress.summary = Some("The child could not resolve its route within its time limit.".into());
                return;
            }
            provider = chain.next(&parent.profile, &mut tried) => provider,
        };
        let Some(provider) = resolved else {
            let reason = chain.exhaustion_error(anyhow::anyhow!("Could not resolve delegation route {}", progress.route));
            fail(progress, format!("{reason:#}"));
            return;
        };
        (provider.turn_config(), provider.options().clone(), target.api_mode)
    } else {
        (parent.config.clone(), parent.options.clone(), parent.wire)
    };
    progress.model.clone_from(&config.model);
    if let Err(e) = std::fs::create_dir_all(&progress.session_dir) { fail(progress, e.to_string()); return; }
    let mut child = match Session::open_for_profile_with_enrollment(&progress.session_dir, Some(&parent.workspace), &parent.profile, parent.native_enrolled) {
        Ok(child) => child,
        Err(error) => { fail(progress, format!("{error:#}")); return; }
    };
    child.set_plugin_runtime(parent.runtime.clone());
    child.child = true;
    if work.grant.limits.terminal_tools && let Some(terminals) = &parent.processes {
        child.enable_child_processes(terminals.clone());
    }
    child.delegation_grant = Some(work.grant);
    progress.status = "running".into(); progress.updated_at = now();
    if let Some(events) = events { let _ = events.send(Event::Subagent(progress.clone())).await; }
    let prompt = child_prompt(&work.goal, &work.context);
    let (tx, rx) = async_channel::unbounded();
    let events = events.cloned();
    let mut live = progress.clone();
    let forward = tokio::spawn(async move {
        while let Ok(event) = rx.recv().await {
            match event {
                Event::Approval { call, answer } => {
                    if let Some(events) = &events {
                        let _ = events.send(Event::Approval { call, answer }).await;
                    } else {
                        let _ = answer.try_send(false);
                    }
                }
                Event::Snapshot(history) => if let Some(turn) = history.turns.last() {
                    let calls: Vec<_> = turn.entries.iter().filter_map(|e| if let Entry::Assistant { calls, .. } = e { Some(calls) } else { None }).flatten().collect();
                    let done = turn.entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).count();
                    live.tool_count = calls.len();
                    live.current_tool = calls.get(done).map(|c| c.name.clone());
                    if let Some(Entry::Assistant { text, .. }) = turn.entries.iter().rev().find(|e| matches!(e, Entry::Assistant { text, .. } if !text.is_empty())) {
                        live.preview = text.chars().rev().take(220).collect::<Vec<_>>().into_iter().rev().collect();
                    }
                    live.updated_at = now();
                    if let Some(events) = &events { let _ = events.send(Event::Subagent(live.clone())).await; }
                },
                Event::Text(_) | Event::Warning(_) | Event::Subagent(_) | Event::MemoryRecall(_) | Event::Usage(_) | Event::Clarification { .. } | Event::Correction { .. } => {}
            }
        }
    });
    let expires_at = crate::hosted_effects::expires_at_ms();
    let controls = child_turn_controls(parent.unattended, progress.background, expires_at, wire);
    let result = {
        let turn = child.execute(config, options, prompt, vec![], tx, cancel.clone(), expires_at.is_none(), controls);
        tokio::pin!(turn);
        tokio::select! {
            outcome = &mut turn => outcome,
            _ = &mut timeout => {
                cancel.cancel();
                turn.await
            }
        }
    };
    let _ = forward.await;
    let turn = child.history().turns.last().cloned();
    progress.tool_count = turn.as_ref().map_or(0, |t| t.entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).count());
    progress.current_tool = None; progress.updated_at = now();
    let answer = turn.as_ref().and_then(|t| t.entries.iter().rev().find_map(|e| match e { Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.clone()), _ => None }));
    match (result, turn.map(|t| t.status)) {
        (Ok(()), Some(Status::Complete)) => { progress.status = "completed".into(); progress.summary = answer.or(Some("(no answer)".into())); }
        (_, Some(Status::Interrupted)) => { progress.status = "interrupted".into(); progress.summary = answer; }
        (Err(e), _) => fail(progress, format!("{e:#}")),
        (_, Some(Status::Failed(why))) => fail(progress, why),
        _ => fail(progress, "The subagent stopped without an answer".into()),
    }
}

fn child_turn_controls(
    parent_unattended: bool,
    background: bool,
    expires_at: Option<i64>,
    wire: Option<crate::cliproxyapi::Wire>,
) -> crate::TurnControls {
    crate::TurnControls {
        unattended: parent_unattended || background,
        volatile_history: expires_at.is_some(),
        hosted_lease_expires_at_ms: expires_at,
        delegate_wire: wire,
        ..Default::default()
    }
}

#[test]
fn children_keep_the_parent_lease_and_cannot_prompt_when_unattended() {
    for (unattended, background, expected) in [(true, false, true), (false, true, true), (false, false, false)] {
        let controls = child_turn_controls(unattended, background, Some(42), Some(crate::cliproxyapi::Wire::CodexResponses));
        assert_eq!(controls.unattended, expected);
        assert!(controls.volatile_history);
        assert_eq!(controls.hosted_lease_expires_at_ms, Some(42));
        assert!(matches!(controls.delegate_wire, Some(crate::cliproxyapi::Wire::CodexResponses)));
    }
    let local = child_turn_controls(false, false, None, None);
    assert!(!local.volatile_history);
    assert_eq!(local.hosted_lease_expires_at_ms, None);
}
