use super::operator::Target;
use crate::{
    client::GatewayClient,
    native_commands::{Action, Parsed, Scope, parse},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Map, Value, json};
use std::io::{self, Write};

const HELP: &str = r#"Inspect or manage a running Mercury profile

Usage: hermes-gateway [gateway] admin [CONNECTION OPTIONS] COMMAND

Connection options:
  [--data-dir PATH] [--profile NAME]            Discover the running local owner (default)
  --url URL [--token-file PATH] [--tls-ca PATH]  Connect to a configured gateway
  HERMES_GATEWAY_URL selects a configured gateway unless --url, --profile,
  or --data-dir is given.

Commands:
  commands [--params JSON]               List commands from the owner's registry
  resolve NAME [--params JSON]           Look up a registered command or alias
  complete [PREFIX] [--params JSON]      Complete a command name
  command TEXT [--params JSON]           Run a registered command (quote TEXT if it has spaces)
  settings show                          Show profile configuration
  settings memory get                    List memory providers and the selected provider
  settings memory set --params JSON      Select a memory provider (provider)
  settings provider get                  Show active model provider settings
  settings provider set --params JSON    Replace active model provider settings
  profiles list                          List profiles visible to the owner connection
  profiles describe [--params JSON]      Describe the current profile or a named profile (name)
  profiles create --params JSON          Create a profile (name, optional soul)
  sessions list [--params JSON]          List stored sessions (e.g. archive, query, limit)
  sessions get --params JSON             Inspect one session (session_id)
  sessions set --params JSON             Change catalog flags (session_id, pinned and/or archived)
  sessions archive --params JSON         Archive a session (session_id)
  sessions restore --params JSON         Restore an archived session (session_id)
  routines list [--params JSON]          List scheduled routines
  routines create --params JSON          Create a routine (prompt, schedule, optional name)
  routines pause|resume|remove|run --params JSON
                                         Operate on a routine by ID or name (name)
  inbox list [--params JSON]             List scheduled Inbox deliveries (optional limit, offset)
  inbox read --params JSON               Mark an Inbox item read or unread (id or session_id, optional read)

--params takes one JSON object after the command. The gateway validates the
parameters and permissions. Successful calls print the owner's JSON result."#;

pub(super) async fn run(target: Target, args: Vec<String>) -> Result<()> {
    if args.is_empty() || (args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help")) {
        println!("{HELP}");
        return Ok(());
    }
    let (method, params) = request(&args)?;
    let client = target.connect().await?;
    let mut attach_on_refusal = None;
    if let Some(session_id) = params["session_id"].as_str() {
        match method {
            "commands.catalog" | "command.resolve" | "command.complete" | "complete.slash" => {
                attach_session(&client, session_id, &params).await?;
            }
            "slash.exec" => match params["command"].as_str().map(parse) {
                Some(Parsed::Builtin { definition, .. }) if definition.action == Action::Help => {
                    if let Err(attach_error) = attach_session(&client, session_id, &params).await {
                        // Read-only help can check native admission after a failed attachment.
                        // Detached help success or a filtered-out command cannot resolve it.
                        if let Err(error) = client.request(method, params).await
                            && error.reason().is_some_and(|reason| reason != "unknown_command")
                        {
                            return Err(error).with_context(|| format!("{method} failed"));
                        }
                        return Err(attach_error);
                    }
                }
                Some(Parsed::Builtin { definition, .. })
                    if matches!(definition.scope, Scope::Chat | Scope::LocalChat) =>
                {
                    attach_on_refusal = Some(session_id);
                }
                Some(Parsed::Plugin { .. }) => attach_on_refusal = Some(session_id),
                _ => {}
            },
            _ => {}
        }
    }
    let result = if let Some(session_id) = attach_on_refusal {
        // Let the server check admission before resuming on the same socket.
        let initial = client.request(method, params.clone()).await;
        if matches!(&initial, Err(error) if error.reason() == Some("not_attached")) {
            attach_session(&client, session_id, &params).await?;
            client.request(method, params).await
        } else {
            initial
        }
    } else {
        client.request(method, params).await
    }
        .with_context(|| format!("{method} failed"))?;
    drop(client);

    let mut stdout = io::stdout().lock();
    serde_json::to_writer(&mut stdout, &result).context("Writing admin result")?;
    writeln!(stdout).context("Writing admin result")
}

async fn attach_session(client: &GatewayClient, session_id: &str, params: &Value) -> Result<()> {
    let mut resume = json!({"session_id": session_id, "omit_messages": true});
    // Preserve native profile and grant validation without forwarding resume options.
    for key in ["profile", "profile_id"] {
        if let Some(value) = params.get(key) {
            resume[key] = value.clone();
        }
    }
    if let Some(reference) = params.get("ref") {
        resume["ref"] = json!({
            "profile_id": reference["profile_id"],
            "session_id": reference["session_id"],
        });
    }
    client
        .request("session.resume", resume)
        .await
        .context("session.resume failed")?;
    Ok(())
}

fn request(args: &[String]) -> Result<(&'static str, Value)> {
    let end = args
        .iter()
        .position(|arg| arg == "--params")
        .unwrap_or(args.len());
    let (words, options) = args.split_at(end);
    if let Some(option) = words.iter().find(|arg| arg.starts_with('-')) {
        let flag = option.split('=').next().unwrap_or(option);
        bail!("Unknown admin option {flag}. Use admin --help");
    }
    let mut params: Map<String, Value> = match options {
        [] => Map::new(),
        [_, raw] => serde_json::from_str(raw).context("--params requires a JSON object")?,
        _ => bail!("Expected one --params JSON object after the admin command"),
    };

    use ParamUse::{Forbidden, Optional, Required};
    let mut words = words.iter().map(String::as_str);
    let (method, param_use) = match (words.next(), words.next(), words.next(), words.next()) {
        (Some("commands"), None, None, None) => ("commands.catalog", Optional),
        (Some("resolve"), Some(name), None, None) if !name.trim().is_empty() => {
            set_operand(&mut params, "name", name)?;
            ("command.resolve", Optional)
        }
        (Some("complete"), prefix, None, None) => {
            set_operand(&mut params, "prefix", prefix.unwrap_or_default())?;
            ("command.complete", Optional)
        }
        (Some("command"), Some(text), None, None) if !text.trim().is_empty() => {
            set_operand(&mut params, "command", text)?;
            ("slash.exec", Optional)
        }
        (Some("settings"), Some("show"), None, None) => {
            params.insert("command".into(), Value::from("/config"));
            ("slash.exec", Forbidden)
        }
        (Some("settings"), Some("memory"), Some("get"), None) => ("memory.providers", Forbidden),
        (Some("settings"), Some("memory"), Some("set"), None) => ("memory.provider.set", Required),
        (Some("settings"), Some("provider"), Some("get"), None) => ("provider.get", Forbidden),
        (Some("settings"), Some("provider"), Some("set"), None) => ("provider.set", Required),
        (Some("profiles"), Some("list"), None, None) => ("profiles.list", Forbidden),
        (Some("profiles"), Some("describe"), None, None) => ("profiles.describe", Optional),
        (Some("profiles"), Some("create"), None, None) => ("profiles.create", Required),
        (Some("sessions"), Some("list"), None, None) => {
            let scope = params.entry("scope").or_insert(Value::Null);
            if scope.is_null() {
                *scope = Value::from("stored");
            }
            ("session.list", Optional)
        }
        (Some("sessions"), Some("get"), None, None) => ("session.info", Required),
        (Some("sessions"), Some("set"), None, None) => ("catalog.session.set", Required),
        (Some("sessions"), Some(action @ ("archive" | "restore")), None, None) => {
            set_operand(&mut params, "archived", action == "archive")?;
            ("catalog.session.set", Required)
        }
        (
            Some("routines"),
            Some(action @ ("list" | "create" | "pause" | "resume" | "remove" | "run")),
            None,
            None,
        ) => {
            set_operand(&mut params, "action", action)?;
            ("cron.manage", if action == "list" { Optional } else { Required })
        }
        (Some("inbox"), Some("list"), None, None) => ("inbox.list", Optional),
        (Some("inbox"), Some("read"), None, None) => ("inbox.read", Required),
        _ => bail!("Unknown or incomplete admin command. Use admin --help"),
    };
    match param_use {
        Required => ensure!(!options.is_empty(), "This admin command requires --params JSON"),
        Forbidden => ensure!(options.is_empty(), "This admin command does not take --params"),
        Optional => {}
    }
    Ok((method, Value::Object(params)))
}

enum ParamUse {
    Forbidden,
    Optional,
    Required,
}

// Positional operands and the command itself are explicit; JSON cannot silently override them.
fn set_operand(params: &mut Map<String, Value>, key: &str, value: impl Into<Value>) -> Result<()> {
    ensure!(!params.contains_key(key), "--params may not override {key}");
    params.insert(key.to_owned(), value.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::request;

    #[test]
    fn inbox_admin_commands_map_to_canonical_rpc_methods() {
        let (method, params) = request(&["inbox".into(), "list".into()]).unwrap();
        assert_eq!(method, "inbox.list");
        assert_eq!(params, serde_json::json!({}));

        let (method, params) = request(&[
            "inbox".into(),
            "read".into(),
            "--params".into(),
            r#"{"id":"run-1","read":true}"#.into(),
        ])
        .unwrap();
        assert_eq!(method, "inbox.read");
        assert_eq!(params, serde_json::json!({"id":"run-1","read":true}));
        assert!(request(&["inbox".into(), "read".into()]).is_err());
    }
}
