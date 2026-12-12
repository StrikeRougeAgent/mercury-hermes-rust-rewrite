use super::{Session, discover};
use crate::client::{ClientOptions, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::{fs, path::PathBuf};

const HELP: &str = "Review managed skills in a running native profile

hermes-gateway gateway skills list [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills show PROPOSAL [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills approve PROPOSAL REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills reject PROPOSAL REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills protect NAME SKILL_REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills unprotect NAME SKILL_REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills graph [NAME] [--offset N] [--limit N] [--history-offset N] [--history-limit N] [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills curator status|pause|resume [--data-dir PATH]
hermes-gateway gateway skills curator configure --idle-seconds N --interval-seconds N --stale-days N --archive-days N [--data-dir PATH]
hermes-gateway gateway skills curator consolidate TARGET MEMBER... [--data-dir PATH]
hermes-gateway gateway skills pin|unpin|restore NAME SKILL_REVISION [--data-dir PATH] [--bot NAME]
hermes-gateway gateway skills rollback NAME SKILL_REVISION [--data-dir PATH] [--bot NAME]";

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let command = args.next().unwrap_or_else(|| "--help".into());
    if is_help(&command) {
        println!("{HELP}");
        return Ok(());
    }
    let mut root = None;
    let mut bot = None;
    let mut operands = Vec::new();
    let mut options = serde_json::Map::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                let path = args.next().context("--data-dir requires a path")?;
                root = Some(PathBuf::from(path));
            }
            "--bot" => bot = Some(args.next().context("--bot requires a name")?),
            "--offset" | "--limit" | "--history-offset" | "--history-limit" | "--idle-seconds"
            | "--interval-seconds" | "--stale-days" | "--archive-days" => {
                let value = args
                    .next()
                    .with_context(|| format!("{arg} requires a number"))?;
                let value = value
                    .parse::<u64>()
                    .with_context(|| format!("Invalid value for {arg}"))?;
                let key = arg.trim_start_matches("--").replace('-', "_");
                ensure!(
                    options.insert(key, json!(value)).is_none(),
                    "Duplicate option {arg}"
                );
            }
            _ if is_help(&arg) => {
                println!("{HELP}");
                return Ok(());
            }
            _ if arg.starts_with('-') => bail!("Unknown option {arg}. Use --help"),
            _ => operands.push(arg),
        }
    }

    let (method, mut params) = match (command.as_str(), operands.as_slice()) {
        ("graph", names) if names.len() <= 1 => {
            ensure!(
                options.keys().all(|key| matches!(
                    key.as_str(),
                    "offset" | "limit" | "history_offset" | "history_limit"
                )),
                "Invalid graph option"
            );
            if let Some(name) = names.first() {
                options.insert("name".into(), json!(name));
            }
            ("skill.learning.graph", json!(options.clone()))
        }
        ("curator", [action]) if matches!(action.as_str(), "status" | "pause" | "resume") => {
            ensure!(options.is_empty(), "Unexpected curator option");
            let method = match action.as_str() {
                "status" => "skill.curator.status",
                "pause" => "skill.curator.pause",
                _ => "skill.curator.resume",
            };
            (method, json!({}))
        }
        ("curator", [action]) if action == "configure" => {
            ensure!(
                options.len() == 4
                    && [
                        "idle_seconds",
                        "interval_seconds",
                        "stale_days",
                        "archive_days"
                    ]
                    .iter()
                    .all(|key| options.contains_key(*key)),
                "Configure requires all four policy options"
            );
            (
                "skill.curator.configure",
                json!({"policy": options.clone()}),
            )
        }
        ("curator", [action, target, members @ ..])
            if action == "consolidate" && !members.is_empty() =>
        {
            ensure!(options.is_empty(), "Unexpected curator option");
            ensure!(
                bot.is_none(),
                "Consolidation is scoped to the owned profile; --bot is not supported"
            );
            (
                "skill.curator.consolidate",
                json!({"target": target, "members": members}),
            )
        }
        ("pin" | "unpin" | "restore", [name, revision]) => {
            ensure!(options.is_empty(), "Unexpected skill option");
            let revision = revision.parse::<u64>().context("Invalid skill revision")?;
            if command == "restore" {
                (
                    "skill.curator.restore",
                    json!({"name": name, "expected_revision": revision}),
                )
            } else {
                (
                    "skill.curator.pin",
                    json!({"name": name, "expected_revision": revision, "pinned": command == "pin"}),
                )
            }
        }
        ("rollback", [name, revision]) => {
            let revision = revision.parse::<u64>().context("Invalid skill revision")?;
            (
                "skill.rollback",
                json!({"name": name, "revision": revision}),
            )
        }
        ("list", []) => ("skill.review.list", json!({})),
        ("show", [id]) => ("skill.review.get", json!({"proposal_id": id})),
        ("approve" | "reject", [id, revision]) => {
            let method = if command == "approve" {
                "skill.review.approve"
            } else {
                "skill.review.reject"
            };
            (
                method,
                json!({"proposal_id": id, "expected_revision": revision}),
            )
        }
        ("protect" | "unprotect", [name, revision]) => {
            let revision = revision.parse::<u64>().context("Invalid skill revision")?;
            (
                "skill.protect",
                json!({"name": name, "expected_revision": revision, "protected": command == "protect"}),
            )
        }
        _ => bail!("Unknown or incomplete managed skill command. Use --help"),
    };
    if !matches!(command.as_str(), "graph" | "curator") {
        ensure!(options.is_empty(), "Unexpected option");
    }
    if let Some(bot) = bot {
        params["bot"] = json!(bot);
    }
    let root = match root {
        Some(root) => root,
        None => Session::default_dir()?,
    };
    let root = fs::canonicalize(root).context("Could not open the profile data directory")?;
    let owner = discover(&root)
        .await?
        .context("Start the local profile gateway first")?;
    ensure!(
        owner.is_native(),
        "Managed skill reviews require the native profile gateway"
    );
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await?;
    let result = client.request(method, params).await;
    client.close();
    println!("{}", serde_json::to_string_pretty(&result?)?);
    Ok(())
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "--help" | "-h")
}
