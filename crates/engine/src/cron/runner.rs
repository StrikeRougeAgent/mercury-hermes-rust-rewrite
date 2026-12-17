use super::{Claim, Outcome, Store};
use crate::{CancellationToken, Config, Entry, Event, Session, Status, Turn};
use anyhow::{Result, ensure};
use async_channel::Sender;
use chrono::Utc;
use std::time::{Duration, Instant};

/// Execute one durable claim. The caller supplies the approval consumer: every
/// tool call still follows Session's approval protocol. No new process is used.
pub async fn execute(
    store: Store,
    claim: Claim,
    mut config: Config,
    events: Sender<Event>,
    cancel: CancellationToken,
) -> Result<Outcome> {
    let outcome = execute_inner(&store, &claim, &mut config, &events, &cancel)
        .await
        .unwrap_or_else(|error| Outcome::Failed {
            error: format!("{error:#}"),
        });
    store.finish(&claim, outcome.clone(), Utc::now())?;
    Ok(outcome)
}
/// Validate a frozen job and derive the same provider and workspace used by the runner.
pub fn prepare_job(store: &Store, claim: &Claim, config: &mut Config) -> Result<std::path::PathBuf> {
    let job = &claim.job;
    if let Some(provider) = job
        .provider
        .as_deref()
        .filter(|provider| !provider.is_empty())
    {
        let base = config.base_url.trim_end_matches('/');
        let matches = provider.trim_end_matches('/') == base
            || match provider {
                "openai" => base == crate::OPENAI,
                "openrouter" => base == crate::OPENROUTER,
                "anthropic" => base == crate::ANTHROPIC,
                "nous" | "nous-portal" => base == crate::portal::INFERENCE.trim_end_matches('/'),
                _ => false,
            };
        ensure!(
            matches,
            "This job's pinned provider is not the configured provider. Select that provider before running this job"
        );
    }
    if let Some(base) = job
        .extra
        .get("base_url")
        .and_then(serde_json::Value::as_str)
        .filter(|base| !base.is_empty())
    {
        ensure!(
            base.trim_end_matches('/') == config.base_url.trim_end_matches('/'),
            "A job cannot reuse this provider's credentials at another endpoint"
        );
    }
    if let Some(model) = &job.model {
        config.model = model.clone();
    }
    config.validate()?;
    let default_workspace = store.profile_root().join("cron").join("workspace");
    let workspace = if let Some(workspace) = &job.workdir {
        workspace.clone()
    } else {
        std::fs::create_dir_all(&default_workspace)?;
        default_workspace
    };
    Ok(workspace)
}
async fn execute_inner(
    store: &Store,
    claim: &Claim,
    config: &mut Config,
    events: &Sender<Event>,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    ensure!(
        claim.job.deliver == "local",
        "Channel delivery requires the gateway owner"
    );
    store.begin(claim, Utc::now())?;
    let prompt = match super::preflight_with_cancel(store, claim, cancel).await {
        Ok(super::Preflight::Agent(prompt)) => prompt,
        Ok(super::Preflight::Done(output)) => return Ok(Outcome::Completed { output }),
        Ok(super::Preflight::Unchanged) => return Ok(Outcome::Completed { output: "No change.".into() }),
        Err(_) if cancel.is_cancelled() || store.cancellation_requested(&claim.run.id).unwrap_or(false) => {
            return Ok(Outcome::Cancelled { reason: "Stopped by the user".into() });
        }
        Err(error) => return Err(error),
    };
    let workspace = prepare_job(store, claim, config)?;
    let mut session =
        Session::open_scheduled(&claim.run.session_dir, &workspace, store.profile_root())?;
    let (send, receive) = async_channel::unbounded();
    let mut inactivity = false;
    let turn_result = {
        let controls = crate::TurnControls { model_route_pinned: claim.job.provider_pinned(), ..Default::default() };
        let turn = session.execute(config.clone(), Default::default(), prompt, Vec::new(), send, cancel.clone(), true, controls);
        tokio::pin!(turn);
        let mut last_activity = Instant::now();
        let mut heartbeat = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                result=&mut turn=>break result,
                event=receive.recv()=>if let Ok(event)=event{last_activity=Instant::now();if events.send(event).await.is_err(){cancel.cancel();}},
                _=heartbeat.tick()=>{
                    if store.cancellation_requested(&claim.run.id).unwrap_or(true){cancel.cancel();}
                    if last_activity.elapsed()>=Duration::from_secs(600){inactivity=true;cancel.cancel();}
                }
            }
        }
    };
    while let Ok(event) = receive.try_recv() {
        let _ = events.try_send(event);
    }
    turn_result?;
    let Some(turn) = session.history().turns.last() else {
        return Ok(Outcome::Failed {
            error: "The scheduled run did not create a conversation turn".into(),
        });
    };
    Ok(match &turn.status {
        Status::Complete => Outcome::Completed { output: assistant_output(turn) },
        Status::Interrupted => Outcome::Cancelled {
            reason: if inactivity {
                "Stopped after ten minutes without activity"
            } else {
                "Stopped by the user"
            }
            .into(),
        },
        Status::Failed(reason) => Outcome::Failed {
            error: reason.clone(),
        },
        Status::Running => Outcome::Failed {
            error: "Run ended without a terminal status".into(),
        },
    })
}

/// Every assistant reply in a turn, joined as a viewer would read them.
pub fn replies(turn: &Turn) -> String {
    turn.entries.iter().filter_map(|entry| match entry {
        Entry::Assistant { text, .. } => Some(text.as_str()),
        _ => None,
    }).collect::<Vec<_>>().join("\n")
}

/// Collect delivery text from a completed agent turn. The transcript retains every entry.
pub fn assistant_output(turn: &Turn) -> String {
    if quiet_turn(turn) { String::new() } else { replies(turn) }
}

/// Whether the turn's final non-empty assistant reply is an intentional silence marker.
/// A turn can carry visible work (tool narration) before that marker; only the final
/// reply decides whether the run is quiet, exactly as [`assistant_output`] does.
pub fn quiet_turn(turn: &Turn) -> bool {
    turn.entries.iter().rev().find_map(|entry| match entry {
        Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    }).is_some_and(is_quiet_reply)
}

/// Whether a reply is a whole silence marker, in any of the forms a model actually
/// emits: fenced or inline-formatted, zero-width padded, truncated or transposed.
/// Prose that merely mentions the marker is not quiet.
pub fn is_quiet_reply(text: &str) -> bool {
    let text = text.trim();
    if text.len() > 96 { return false; }
    let text: String = text.chars().filter(|character| !is_invisible(*character)).collect();
    let mut marker = text.trim();
    if let Some(fenced) = marker.strip_prefix("```").and_then(|body| body.strip_suffix("```")) {
        if let Some((_, body)) = fenced.split_once('\n') {
            marker = body.trim();
        }
    }
    while let Some(inline) = marker.strip_prefix('`').and_then(|body| body.strip_suffix('`')) {
        marker = inline.trim();
    }
    let Some(inner) = marker.strip_prefix('[') else { return false };
    let closed = inner.strip_suffix(']');
    let token = closed.unwrap_or(inner).trim().to_ascii_uppercase();
    matches!(token.as_str(), "SILENT" | "SLENT" | "SLIENT")
        || (closed.is_none() && "SILENT".starts_with(&token))
}

/// Whether more text could still turn this into a whole silence marker.
///
/// A running turn's reply is projected as it grows, so a partial marker (`[SI`, an
/// opening backtick, an unclosed fence) must already be withheld; anything that has
/// diverged from every marker form is not. It errs towards withholding: a false
/// positive hides text only until it diverges.
pub fn could_be_quiet_reply(text: &str) -> bool {
    let text = text.trim();
    // The length limit is checked before invisibles are stripped, and appending only grows it.
    if text.len() > 96 { return false; }
    let text: String = text.chars().filter(|character| !is_invisible(*character)).collect();
    could_be_marker(text.trim())
}

fn could_be_marker(mut marker: &str) -> bool {
    loop {
        // A fenced block drops its language line; the closing fence may still be coming.
        if let Some(fenced) = marker.strip_prefix("```") {
            let Some((_, body)) = fenced.split_once('\n') else { return true };
            marker = body.trim_end();
            marker = match marker.strip_suffix("```") {
                Some(body) => body.trim(),
                // A closing fence may still be arriving; its backticks are not content.
                None => marker.trim_end_matches('`').trim_end(),
            };
            continue;
        }
        // Inline code may still be waiting for its closing backtick.
        let Some(inline) = marker.strip_prefix('`') else { break };
        marker = match inline.strip_suffix('`') {
            Some(inner) => inner.trim(),
            None => inline.trim_start(),
        };
    }
    // An empty remainder can still grow into a marker.
    let Some(inner) = marker.strip_prefix('[') else { return marker.is_empty() };
    match inner.strip_suffix(']') {
        Some(closed) => matches!(closed.trim().to_ascii_uppercase().as_str(), "SILENT" | "SLENT" | "SLIENT"),
        // The closing bracket may still come, and a damaged token only needs that bracket.
        None => {
            let token = inner.trim().to_ascii_uppercase();
            ["SILENT", "SLENT", "SLIENT"].iter().any(|accepted| accepted.starts_with(&token))
        }
    }
}

fn is_invisible(character: char) -> bool {
    matches!(character,
        '\u{00ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
        '\u{2060}'..='\u{2069}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_text_uses_the_last_nonempty_assistant_reply() {
        let mut turn = Turn {
            attachments: vec![],
            prompt: "scheduled prompt".into(),
            context: String::new(),
            model: "fixture".into(),
            entries: vec![],
            status: Status::Complete,
            message_times: vec![],
        };
        for (replies, expected) in [
            (["[SILENT]", "complete", ""], "[SILENT]\ncomplete\n"),
            (["working", "[SILENT]", " "], ""),
        ] {
            turn.entries = replies.into_iter().map(|text| Entry::Assistant {
                text: text.into(), calls: vec![], continuation: None,
            }).collect();
            assert_eq!(assistant_output(&turn), expected);
        }
    }

    #[test]
    fn a_turn_is_quiet_only_when_its_final_reply_is_a_marker() {
        let turn = |replies: &[&str]| Turn {
            attachments: vec![], prompt: "scheduled".into(), context: String::new(),
            model: "fixture".into(), status: Status::Complete, message_times: vec![],
            entries: replies.iter().map(|text| Entry::Assistant {
                text: text.to_string(), calls: vec![], continuation: None,
            }).collect(),
        };
        for quiet in [
            &["[SILENT]"][..], &["Checking the fixture.", "[SILENT]"][..],
            &["`[SILENT]`", ""][..], &["done", "[SILENT]"][..],
        ] {
            assert!(quiet_turn(&turn(quiet)), "{quiet:?}");
        }
        for content in [
            &[][..], &[""][..], &["[SILENT]", "Here is the report"][..],
            &["Example [SILENT]"][..],
        ] {
            assert!(!quiet_turn(&turn(content)), "{content:?}");
        }
    }

    #[test]
    fn a_growing_reply_is_withheld_while_it_could_still_be_a_marker() {
        for growing in [
            "", "[", "[S", "[SI", "[SLENT", "[SLIENT", "[\u{200b}SI", "[ silent", "`", "`[SI",
            "```", "```text", "```text\n[SI", "```text\n[SILENT]\n", "```text\n[SILENT]\n``",
        ] {
            assert!(could_be_quiet_reply(growing), "{growing:?}");
        }
        for content in [
            "Hello", "[URGENT]", "[SILVER]", "[SILENT] then more", "`done`",
            "```text\nReport", "Example [SILENT]",
        ] {
            assert!(!could_be_quiet_reply(content), "{content:?}");
        }
        // The 96-character bound is checked before appending can only grow the text.
        assert!(could_be_quiet_reply(&format!("[{}SILENT]", " ".repeat(88))));
        assert!(!could_be_quiet_reply(&format!("[{}SILENT]", " ".repeat(89))));
    }

    #[test]
    fn a_quiet_reply_is_a_whole_marker_even_when_formatted_or_damaged() {
        for quiet in [
            "[SILENT]", "[ silent ]", "`[\u{200b}SILENT]`", "```text\n[SILENT]\n```",
            "[SLENT]", "[SLIENT]", "[SIL", "[",
        ] {
            assert!(is_quiet_reply(quiet), "{quiet:?}");
        }
        for content in [
            "", "[]", "[URGENT]", "[SILVER]", "[SLIENT] was typed by mistake",
            "Example [SILENT]", "[SILENT]\nHere is the report", "```text\n[SILENT]\nReport content\n```",
        ] {
            assert!(!is_quiet_reply(content), "{content:?}");
        }
        assert!(is_quiet_reply(&format!("[{}SILENT]", " ".repeat(88))));
        assert!(!is_quiet_reply(&format!("[{}SILENT]", " ".repeat(89))));
    }
}
