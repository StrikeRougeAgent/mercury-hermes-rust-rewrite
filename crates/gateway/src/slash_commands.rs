//! Discovery and admission for native and registered plugin commands.

use super::native_commands::{
    Access, Action, Arguments, Busy, DEFINITIONS, Definition, Gate, Parsed, RETIRED_HINT, Scope,
    canonical_word, is_reserved, parse,
};
use super::{
    LiveSession, Peer, RpcError, RpcResult, Shared, lock, optional_string, required_string,
};
use hermes_engine::{
    plugins::{PluginCommand, PluginStatus, PythonPlugin},
    settings::ProfileSettings,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

const PLUGIN_CATEGORY: &str = "Plugin commands";

fn plugin_claims<'a>(
    inventory: &'a [PluginStatus],
) -> (
    BTreeMap<String, (&'a PluginStatus, &'a PluginCommand)>,
    HashMap<String, Vec<String>>,
) {
    let mut claims: HashMap<String, Vec<(&PluginStatus, &PluginCommand)>> = HashMap::new();
    for status in inventory {
        if status.issue.is_some() {
            continue;
        }
        for command in &status.commands {
            let name = canonical_word(&command.name);
            if name.is_empty() || is_reserved(&name) {
                continue;
            }
            claims.entry(name).or_default().push((status, command));
        }
    }
    let mut conflicts = HashMap::new();
    let mut unique = BTreeMap::new();
    for (name, owners) in claims {
        if owners.len() > 1 {
            let mut labels: Vec<_> = owners.iter().map(|(s, _)| s.title.clone()).collect();
            labels.sort();
            labels.dedup();
            conflicts.insert(name, labels);
        } else if let Some((status, command)) = owners.into_iter().next() {
            unique.insert(name, (status, command));
        }
    }
    (unique, conflicts)
}

#[derive(Serialize)]
struct CommandDescription {
    description: String,
    category: &'static str,
    argument_mode: Option<String>,
    args_hint: String,
    desktop: Option<String>,
    scope: &'static str,
    busy_policy: &'static str,
}

impl CommandDescription {
    fn builtin(definition: &Definition) -> Self {
        Self {
            description: definition.description.into(),
            category: definition.category,
            argument_mode: Some(
                match definition.arguments {
                    Arguments::None => "none",
                    Arguments::Optional => "optional",
                    Arguments::Required => "required",
                }
                .into(),
            ),
            args_hint: definition.hint.into(),
            desktop: None,
            scope: match definition.scope {
                Scope::Profile => "profile",
                Scope::Chat => "chat",
                Scope::LocalChat => "local_chat",
            },
            busy_policy: match definition.busy {
                Busy::Allow => "allow",
                Busy::Idle => "idle",
                Busy::Handler => "handler",
            },
        }
    }

    fn plugin(command: &PluginCommand) -> Self {
        Self {
            description: command.description.clone(),
            category: PLUGIN_CATEGORY,
            argument_mode: command.argument_mode.clone(),
            args_hint: command.args_hint.clone(),
            desktop: None,
            scope: "local_chat",
            busy_policy: "handler",
        }
    }

    fn help(&self, name: &str) -> String {
        if self.args_hint.is_empty() {
            format!("{name}  {}", self.description)
        } else {
            format!("{name} {}  {}", self.args_hint, self.description)
        }
    }
}

#[derive(Default)]
struct CommandCatalog {
    commands: BTreeMap<String, CommandDescription>,
    canon: BTreeMap<String, String>,
    plugin_commands: BTreeMap<String, String>,
    plugin_status: Vec<Value>,
}

impl CommandCatalog {
    fn insert(&mut self, name: &str, aliases: &[&str], description: CommandDescription) {
        let path = format!("/{name}");
        self.canon.insert(path.clone(), path.clone());
        for alias in aliases {
            self.canon.insert(format!("/{alias}"), path.clone());
        }
        self.commands.insert(path, description);
    }

    fn resolve(&self, raw: &str) -> RpcResult {
        if let Parsed::Retired { name } = parse(raw) {
            return Err(retired_command(&name));
        }
        let name = format!("/{}", normalized_path(raw));
        let canonical = self
            .canon
            .get(&name)
            .ok_or_else(|| unknown_command(&name))?;
        let description = &self.commands[canonical];
        let mut result = serde_json::to_value(description).map_err(RpcError::internal)?;
        result["canonical"] = json!(canonical);
        result["name"] = json!(name);
        Ok(result)
    }

    fn manifest(self) -> Value {
        let mut pairs = Vec::new();
        let mut categories: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        for (name, description) in &self.commands {
            let pair = json!([name, description.description]);
            pairs.push(pair.clone());
            categories
                .entry(description.category)
                .or_default()
                .push(pair);
        }
        let categories: Vec<_> = categories
            .into_iter()
            .map(|(name, pairs)| json!({"name":name,"pairs":pairs}))
            .collect();
        json!({"pairs":pairs,"canon":self.canon,"commands":self.commands,"categories":categories,
            "plugin_commands":self.plugin_commands,"plugin_status":self.plugin_status,
            "skills":[],"subscriptions":[]})
    }
}

fn normalized_path(raw: &str) -> String {
    raw.trim_start()
        .trim_start_matches('/')
        .split_whitespace()
        .map(canonical_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn retired_command(name: &str) -> RpcError {
    RpcError::new(
        4004,
        "command_retired",
        format!("/{name} was retired. {RETIRED_HINT}"),
    )
}

fn unknown_command(path: &str) -> RpcError {
    RpcError::new(
        4004,
        "unknown_command",
        format!("{path} is unavailable for this client"),
    )
}

fn private_command() -> RpcError {
    RpcError::new(
        4403,
        "permission_denied",
        "This command requires the private local profile client",
    )
}

fn native_command(peer: &Peer) -> Result<(), RpcError> {
    if peer.canonical {
        Ok(())
    } else {
        Err(RpcError::new(
            4403,
            "permission_denied",
            "A native session is required",
        ))
    }
}

fn local_chat(session: &LiveSession) -> Result<(), RpcError> {
    if lock(&session.summary).archived {
        return Err(RpcError::new(
            4001,
            "session_archived",
            "This command requires an active session",
        ));
    }
    if !matches!(
        lock(&session.settings).source.as_str(),
        "cli" | "tui" | "gui" | "desktop" | "rust"
    ) {
        return Err(RpcError::new(
            4403,
            "permission_denied",
            "This command is unavailable for this session source",
        ));
    }
    Ok(())
}

impl Shared {
    async fn command_attachment(&self, id: &str, peer: &Peer) -> Option<Arc<LiveSession>> {
        let session = self.sessions.lock().await.get(id).cloned()?;
        let attached = lock(&session.peers).contains_key(&peer.id);
        attached.then_some(session)
    }

    fn command_enabled(&self, gate: Gate) -> bool {
        match gate {
            Gate::Always => true,
            Gate::Cpa => self.cpa_command_enabled(),
            Gate::Ego => self.ego_available(),
            Gate::Checkpoints => ProfileSettings::load(self.library.root())
                .is_ok_and(|settings| settings.checkpoints_enabled),
        }
    }

    async fn command_catalog(
        &self,
        params: &Value,
        peer: &Peer,
    ) -> Result<CommandCatalog, RpcError> {
        let mut catalog = CommandCatalog::default();
        if !peer.canonical || peer.member.is_some() {
            return Ok(catalog);
        }
        let selected = optional_string(params, "session_id")?;
        let attached = match selected {
            Some(id) => self.command_attachment(id, peer).await,
            None => None,
        };
        let chat = selected.is_none() || attached.is_some();
        let local = peer.local_native
            && (selected.is_none()
                || attached
                    .as_deref()
                    .is_some_and(|session| local_chat(session).is_ok()));
        let cpa = local && self.command_enabled(Gate::Cpa);
        let ego = local && self.command_enabled(Gate::Ego);
        let checkpoints = chat && self.command_enabled(Gate::Checkpoints);

        for definition in DEFINITIONS {
            let available = match definition.gate {
                Gate::Always => true,
                Gate::Cpa => cpa,
                Gate::Ego => ego,
                Gate::Checkpoints => checkpoints,
            };
            let scoped = match definition.scope {
                Scope::Profile => true,
                Scope::Chat => chat,
                Scope::LocalChat => local,
            };
            if !available || !scoped || definition.access == Access::Private && !peer.local_native {
                continue;
            }
            catalog.insert(
                definition.path,
                definition.aliases,
                CommandDescription::builtin(definition),
            );
            if matches!(definition.action, Action::Cpa | Action::Identity) {
                catalog
                    .plugin_commands
                    .insert(definition.path.into(), definition.description.into());
            }
        }
        if local {
            let inventory = self.plugins.inventory().await;
            let (commands, conflicts) = plugin_claims(&inventory);
            for (name, (_, command)) in commands {
                catalog.insert(&name, &[], CommandDescription::plugin(command));
                catalog
                    .plugin_commands
                    .insert(name, command.description.clone());
            }
            catalog.plugin_status = inventory
                .iter()
                .map(|status| {
                    let mut names: Vec<_> = conflicts
                        .iter()
                        .filter(|(name, owners)| {
                            owners.contains(&status.title)
                                && status
                                    .commands
                                    .iter()
                                    .any(|c| canonical_word(&c.name) == **name)
                        })
                        .map(|(name, _)| name)
                        .collect();
                    names.sort_unstable();
                    json!({"id":status.id,"title":status.title,"issue":status.issue,
                    "unsupported":status.unsupported,"conflicts":names,"contributions":status.contribution_catalog()})
                })
                .collect();
        }
        Ok(catalog)
    }

    /// Profile-level discovery works before a chat has been created.
    pub(crate) async fn commands_catalog(&self, params: &Value, peer: &Peer) -> RpcResult {
        Ok(self.command_catalog(params, peer).await?.manifest())
    }

    pub(super) async fn command_resolve(&self, params: &Value, peer: &Peer) -> RpcResult {
        native_command(peer)?;
        let name = required_string(params, "name")?;
        self.command_catalog(params, peer).await?.resolve(name)
    }

    pub(super) async fn command_complete(&self, params: &Value, peer: &Peer) -> RpcResult {
        native_command(peer)?;
        let raw = optional_string(params, "prefix")?.unwrap_or_default();
        let mut prefix = format!("/{}", normalized_path(raw));
        if prefix.len() > 1 && raw.ends_with(char::is_whitespace) {
            prefix.push(' ');
        }
        let catalog = self.command_catalog(params, peer).await?;
        let items: Vec<_> = catalog
            .canon
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            .map(|(path, canonical)| {
                json!({"text":path,"canonical":canonical,
                "description":catalog.commands[canonical].description})
            })
            .collect();
        Ok(json!({"items":items}))
    }

    /// Stock `complete.slash` (upstream `CompleteSlashParams`/`CompleteSlashResult`):
    /// the composer `text` token filtered over the same catalog as `command.complete`,
    /// returned as stock `CompletionItem` rows (`text`/`display`/`meta`/`kind`) carrying
    /// the Mercury-native `canonical`/`description` fields, plus `replace_from`.
    /// `session_id`/`profile` scope the catalog through `command_catalog` unchanged.
    pub(super) async fn complete_slash(&self, params: &Value, peer: &Peer) -> RpcResult {
        native_command(peer)?;
        // Stock callers send the composer `text`; a Mercury-native caller may send the
        // bare `prefix` `command.complete` accepts. Stock semantics: a `text` that does
        // not start with `/` completes nothing.
        let raw = match optional_string(params, "text")? {
            Some(text) if text.starts_with('/') => text.to_owned(),
            Some(_) => return Ok(json!({"items": []})),
            None => match optional_string(params, "prefix")? {
                Some(prefix) => format!("/{prefix}"),
                None => return Ok(json!({"items": []})),
            },
        };
        let mut prefix = format!("/{}", normalized_path(&raw));
        if prefix.len() > 1 && raw.ends_with(char::is_whitespace) {
            prefix.push(' ');
        }
        let catalog = self.command_catalog(params, peer).await?;
        let items: Vec<_> = catalog
            .canon
            .iter()
            .filter(|(path, _)| path.starts_with(&prefix))
            .map(|(path, canonical)| {
                let description = &catalog.commands[canonical].description;
                json!({"text":path,"display":path,"meta":description,"kind":"command",
                "canonical":canonical,"description":description})
            })
            .collect();
        // Upstream counts columns in characters: the accepted item replaces from after
        // the last space, or after the leading `/` for a bare command token.
        let replace_from = raw
            .rfind(' ')
            .map_or(1, |space| raw[..space].chars().count() + 1);
        Ok(json!({"items":items,"replace_from":replace_from}))
    }

    async fn command_help(&self, args: &str, params: &Value, peer: &Peer) -> RpcResult {
        let catalog = self.command_catalog(params, peer).await?;
        if !args.trim().is_empty() {
            let result = catalog.resolve(args)?;
            let name = result["canonical"]
                .as_str()
                .expect("resolved command has a canonical name");
            return Ok(
                json!({"type":"exec","output":catalog.commands[name].help(name),"result":result}),
            );
        }
        let output = catalog
            .canon
            .iter()
            .map(|(name, canonical)| catalog.commands[canonical].help(name))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(json!({"type":"exec","output":output,"result":catalog.manifest()}))
    }

    async fn command_chat(
        &self,
        params: &Value,
        peer: &Peer,
    ) -> Result<Arc<LiveSession>, RpcError> {
        let id = required_string(params, "session_id")?;
        self.command_attachment(id, peer).await.ok_or_else(|| {
            RpcError::new(
                4001,
                "not_attached",
                "Resume the session on this socket before controlling it",
            )
        })
    }

    pub(crate) async fn slash_exec(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        native_command(peer)?;
        match parse(required_string(params, "command")?) {
            Parsed::Builtin { definition, args } => {
                self.execute_native(definition, args, params, peer).await
            }
            Parsed::Retired { name } => Err(retired_command(&name)),
            Parsed::Reserved { name } => Err(unknown_command(&format!("/{name}"))),
            Parsed::Plugin { name, args } => {
                if !peer.local_native {
                    return Err(private_command());
                }
                let session = self.command_chat(params, peer).await?;
                local_chat(&session)?;
                self.execute_plugin(&name, args, session).await
            }
            Parsed::Invalid => Err(RpcError::invalid(
                "command must contain a slash command name",
            )),
        }
    }

    async fn execute_native(
        self: &Arc<Self>,
        definition: &Definition,
        args: &str,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        if definition.access == Access::Private && !peer.local_native {
            return Err(private_command());
        }
        if !self.command_enabled(definition.gate) {
            return Err(match definition.gate {
                Gate::Cpa => RpcError::new(4004, "unknown_command", super::cpa_status::UNAVAILABLE),
                Gate::Ego => RpcError::new(
                    4004,
                    "ego_unavailable",
                    "Enable Reliquary Ego for this profile.",
                ),
                _ => unknown_command(&format!("/{}", definition.path)),
            });
        }
        let session = match definition.scope {
            Scope::Profile => None,
            Scope::Chat | Scope::LocalChat => {
                let session = self.command_chat(params, peer).await?;
                if definition.scope == Scope::LocalChat {
                    local_chat(&session)?;
                }
                if definition.busy == Busy::Idle {
                    let view = lock(&session.view);
                    if view.running {
                        let message = match definition.action {
                            Action::Cpa | Action::CpaQuota => super::cpa_status::BUSY,
                            _ => "Finish the active turn before retrying this command.",
                        };
                        return Err(RpcError::fenced("session_busy", message, &view));
                    }
                }
                Some(session)
            }
        };
        match definition.arguments {
            Arguments::None if !args.trim().is_empty() => {
                return Err(RpcError::invalid(format!(
                    "/{} takes no arguments",
                    definition.path
                )));
            }
            Arguments::Required if args.trim().is_empty() => {
                return Err(RpcError::invalid(format!(
                    "Usage: /{} {}",
                    definition.path, definition.hint
                )));
            }
            _ => {}
        }
        if definition.action == Action::Help {
            return self.command_help(args, params, peer).await;
        }
        self.run_native_command(definition.action, args, params, peer, session)
            .await
    }

    async fn execute_plugin(
        &self,
        name: &str,
        arguments: &str,
        session: Arc<LiveSession>,
    ) -> RpcResult {
        let settings = lock(&session.settings).clone();
        let inventory = self.plugins.inventory().await;
        let (commands, conflicts) = plugin_claims(&inventory);
        if conflicts.contains_key(name) {
            return Err(RpcError::new(
                4004,
                "ambiguous_command",
                format!("/{name} is claimed by multiple plugins; disable one owner"),
            ));
        }
        let (status, metadata) = commands.get(name).ok_or_else(|| {
            RpcError::new(
                4004,
                "unknown_command",
                format!("No enabled plugin provides /{name}"),
            )
        })?;
        let handle: &PythonPlugin = status.handle.as_ref().ok_or_else(|| {
            RpcError::new(
                4004,
                "plugin_unavailable",
                format!("Plugin {} has no active command worker", status.title),
            )
        })?;
        if !self.plugins.is_current(handle).await {
            return Err(RpcError::new(
                4004,
                "plugin_unavailable",
                "Plugin was disabled or replaced; refresh command discovery",
            ));
        }
        let cwd = settings
            .cwd
            .as_ref()
            .and_then(|path| path.to_str())
            .unwrap_or("");
        let session_id = lock(&session.summary).id.clone();
        let session_key = local_session_key(&self.profile_name, &session_id);
        let chat = lock(&session.config).clone();
        let response = handle.request_for_chat(chat, "hermes/command", json!({"name":metadata.name,"arguments":arguments,
            "context":{"source":{"platform":"local","chat_id":session_id,"chat_type":"dm","profile_name":self.profile_name},
                "session_id":session_id,"session_key":session_key,"platform":"local","cwd":cwd}}))
            .await.map_err(|error| RpcError::new(4004, "command_failed", format!("Plugin command failed: {error}")))?;
        if !self.plugins.is_current(handle).await {
            return Err(RpcError::new(
                4004,
                "plugin_unavailable",
                "Plugin was disabled while the command was running",
            ));
        }
        let output = match response {
            Value::Null => String::new(),
            Value::String(text) => text,
            other => {
                return Err(RpcError::new(
                    4004,
                    "invalid_command_result",
                    format!("Plugin command returned {}, expected text or null", other),
                ));
            }
        };
        Ok(json!({"type":"exec","output":output}))
    }
}

fn local_session_key(profile_name: &str, session_id: &str) -> String {
    let profile = match profile_name {
        "default" => "main",
        "main" => "main~",
        other => other,
    };
    format!("agent:{profile}:local:dm:{session_id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Gateway, GatewayConfig};
    use axum::{Json, Router, extract::State, routing::post};
    use std::{
        fs,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    async fn model_request(
        State(requests): State<Arc<AtomicUsize>>,
        Json(_): Json<Value>,
    ) -> Json<Value> {
        requests.fetch_add(1, Ordering::SeqCst);
        Json(
            json!({"choices":[{"message":{"role":"assistant","content":"unexpected model call"}}]}),
        )
    }

    fn local_peer() -> Peer {
        Peer {
            id: crate::new_id(),
            events: std::sync::Arc::default(),
            stop: crate::CancellationToken::new(),
            canonical: true,
            local_native: true,
            verified_identity: None, member: None,
            provider_admin: true,
            principal: None,
            allow_unattached: false,
        }
    }

    async fn rpc(shared: &Arc<Shared>, peer: &Peer, method: &str, params: Value) -> RpcResult {
        shared.dispatch(method, &params, peer).await
    }

    fn status(id: &str, name: &str) -> PluginStatus {
        PluginStatus {
            id: id.into(),
            title: id.into(),
            commands: vec![PluginCommand {
                name: name.into(),
                description: format!("{id} command"),
                args_hint: "[text]".into(),
                argument_mode: None,
            }],
            provider: None,
            issue: None,
            unsupported: Vec::new(),
            contributions: Vec::new(),
            handle: None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn complete_slash_returns_stock_shaped_matches_for_slash_text() {
        let home = TempDir::new().unwrap();
        let config = Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture-model".into(),
            api_key: String::new(),
        };
        let gateway = Gateway::start(GatewayConfig::new(home.path(), config))
            .await
            .unwrap();
        let peer = local_peer();
        let texts = |result: &Value| {
            result["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["text"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };

        // A bare `/` browses the catalog; a token filters it exactly like
        // `command.complete` filters by `prefix`.
        let slash = rpc(
            &gateway.shared,
            &peer,
            "complete.slash",
            json!({"text": "/st"}),
        )
        .await
        .unwrap();
        let native = rpc(
            &gateway.shared,
            &peer,
            "command.complete",
            json!({"prefix": "st"}),
        )
        .await
        .unwrap();
        assert_eq!(texts(&slash), texts(&native));
        assert!(texts(&slash).contains(&"/status".to_owned()));
        assert_eq!(slash["replace_from"], 1);
        let first = &slash["items"][0];
        assert_eq!(first["display"], first["text"]);
        assert_eq!(first["kind"], "command");
        assert_eq!(first["meta"], first["description"]);
        assert!(first["canonical"].as_str().is_some_and(|name| !name.is_empty()));

        // Stock params accept session/profile scoping without changing the shape.
        let scoped = rpc(
            &gateway.shared,
            &peer,
            "complete.slash",
            json!({"text": "/st", "session_id": null, "profile": null}),
        )
        .await
        .unwrap();
        assert_eq!(texts(&scoped), texts(&slash));

        // No leading slash: stock completes nothing and reports no replace column.
        let plain = rpc(
            &gateway.shared,
            &peer,
            "complete.slash",
            json!({"text": "st"}),
        )
        .await
        .unwrap();
        assert_eq!(plain["items"], json!([]));
        assert!(plain["replace_from"].is_null());

        // Unknown token: empty items, replace column after the `/`.
        let missing = rpc(
            &gateway.shared,
            &peer,
            "complete.slash",
            json!({"text": "/no-such-command-xyz"}),
        )
        .await
        .unwrap();
        assert_eq!(missing["items"], json!([]));
        assert_eq!(missing["replace_from"], 1);

        // After a space the accepted item replaces from the next column.
        let argument = rpc(
            &gateway.shared,
            &peer,
            "complete.slash",
            json!({"text": "/status "}),
        )
        .await
        .unwrap();
        assert_eq!(argument["replace_from"], 8);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn names_are_normalized_and_native_names_reserved() {
        assert_eq!(canonical_word("  /My_Command "), "my-command");
        assert!(is_reserved("/Codex_Runtime"));
        assert!(!is_reserved("/my_plugin"));
    }

    #[test]
    fn loop_catalog_entry_is_attached_chat_and_accepts_optional_arguments() {
        let definition = DEFINITIONS
            .iter()
            .find(|definition| definition.action == Action::Loop)
            .unwrap();
        let mut catalog = CommandCatalog::default();
        catalog.insert(
            definition.path,
            definition.aliases,
            CommandDescription::builtin(definition),
        );
        let resolved = catalog.resolve("/loop").unwrap();
        assert_eq!(resolved["canonical"], "/loop");
        assert_eq!(resolved["argument_mode"], "optional");
        assert_eq!(resolved["scope"], "chat");
        assert_eq!(resolved["busy_policy"], "allow");
        assert!(
            resolved["args_hint"]
                .as_str()
                .unwrap()
                .contains("--forever")
        );
    }

    #[test]
    fn split_preserves_trailing_argument_whitespace() {
        let (name, arguments) = "tool  first arg\twith spacing"
            .split_once(char::is_whitespace)
            .unwrap();
        assert_eq!(name, "tool");
        assert_eq!(arguments, " first arg\twith spacing");
    }

    #[test]
    fn local_session_key_uses_stock_default_profile_mapping() {
        assert_eq!(
            local_session_key("default", "sid-1"),
            "agent:main:local:dm:sid-1"
        );
        assert_eq!(
            local_session_key("main", "sid-1"),
            "agent:main~:local:dm:sid-1"
        );
    }

    #[test]
    fn command_claims_omit_builtin_and_ambiguous_names() {
        let mut partial = status("partial", "still-available");
        partial.unsupported.push("memory provider".into());
        let inventory = vec![
            status("one", "hello_world"),
            status("two", "hello-world"),
            status("three", "help"),
            partial,
        ];
        let (unique, conflicts) = plugin_claims(&inventory);
        assert!(!unique.contains_key("hello-world"));
        assert!(!unique.contains_key("help"));
        assert!(unique.contains_key("still-available"));
        assert_eq!(conflicts.get("hello-world").unwrap(), &["one", "two"]);
    }

    #[tokio::test]
    async fn attached_clients_discover_and_execute_local_plugin_without_model_turn() {
        if hermes_engine::plugins::python_host().is_none() {
            return;
        }
        let home = TempDir::new().unwrap();
        let plugin_dir = home.path().join("plugins/fixture-command");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("plugin.yaml"),
            "name: fixture-command\nversion: 0.0.1\n",
        )
        .unwrap();
        fs::write(
            plugin_dir.join("__init__.py"),
            r#"
import json

def execute(args, *, source=None, session_id=None, session_key=None, platform=None):
    return json.dumps({"args": args, "source": vars(source), "session_id": session_id,
        "session_key": session_key, "platform": platform})

def register(host):
    host.register_command("fixture-greet", execute, description="Fixture greeting",
        args_hint="<text>", argument_mode="mixed")
"#,
        )
        .unwrap();
        crate::install_python_fixture(home.path(), hermes_engine::plugins::Installed {
            name: "fixture-command".into(), title: "Fixture Command".into(), version: "0.0.1".into(),
            enabled: true, servers: vec!["python".into()], ..Default::default()
        });

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let model_address = listener.local_addr().unwrap();
        let model_requests = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/v1/chat/completions", post(model_request))
            .with_state(model_requests.clone());
        let model = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: format!("http://{model_address}/v1"),
            model: "fixture-model".into(),
            api_key: "fixture-secret".into(),
        };
        let gateway = Gateway::start(GatewayConfig::new(home.path(), config))
            .await
            .unwrap();
        let first = local_peer();
        let second = local_peer();

        let first_catalog = rpc(&gateway.shared, &first, "commands.catalog", json!({}))
            .await
            .unwrap();
        let second_catalog = rpc(&gateway.shared, &second, "commands.catalog", json!({}))
            .await
            .unwrap();
        assert_eq!(first_catalog, second_catalog);
        assert_eq!(
            first_catalog["plugin_commands"]["fixture-greet"],
            "Fixture greeting"
        );
        assert_eq!(
            first_catalog["commands"]["/fixture-greet"]["argument_mode"],
            "mixed"
        );

        let created = rpc(
            &gateway.shared,
            &first,
            "session.create",
            json!({"source":"gui"}),
        )
        .await
        .unwrap();
        let session_id = created["session_id"]
            .as_str()
            .or_else(|| created["stored_session_id"].as_str())
            .expect("session.create returns its session id")
            .to_owned();
        rpc(
            &gateway.shared,
            &second,
            "session.resume",
            json!({"session_id":session_id}),
        )
        .await
        .unwrap();
        let executed = rpc(
            &gateway.shared,
            &second,
            "slash.exec",
            json!({
                "session_id":session_id, "command":"FIXTURE_GREET  hello world"
            }),
        )
        .await
        .unwrap();
        assert_eq!(executed["type"], "exec");
        let callback: Value = serde_json::from_str(executed["output"].as_str().unwrap()).unwrap();
        assert_eq!(callback["args"], " hello world");
        assert_eq!(callback["session_id"], session_id);
        assert_eq!(
            callback["session_key"],
            local_session_key(&gateway.shared.profile_name, &session_id)
        );
        assert_eq!(callback["platform"], "local");
        assert_eq!(callback["source"]["platform"], "local");
        assert_eq!(callback["source"]["chat_id"], session_id);
        assert_eq!(callback["source"]["chat_type"], "dm");
        assert_eq!(
            callback["source"]["profile_name"],
            gateway.shared.profile_name
        );

        assert!(
            rpc(
                &gateway.shared,
                &first,
                "slash.exec",
                json!({
                    "session_id":session_id, "command":"prefix-fixture-greet hi"
                })
            )
            .await
            .is_err()
        );
        hermes_engine::plugins::set_enabled(
            gateway.shared.library.root(),
            "fixture-command",
            false,
        )
        .unwrap();
        let refreshed = rpc(&gateway.shared, &first, "commands.catalog", json!({}))
            .await
            .unwrap();
        assert!(refreshed["plugin_commands"]["fixture-greet"].is_null());
        assert!(
            rpc(
                &gateway.shared,
                &second,
                "slash.exec",
                json!({
                    "session_id":session_id, "command":"fixture-greet hi"
                })
            )
            .await
            .is_err()
        );
        assert_eq!(model_requests.load(Ordering::SeqCst), 0);
        gateway.shutdown().await.unwrap();
        model.abort();
    }
}
