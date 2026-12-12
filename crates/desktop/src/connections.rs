//! Settings › Gateways (settings/gateway-settings.tsx): connection mode
//! (Local · Remote · Hermes Cloud · SSH), the remote URL and session token,
//! SSH host details with ~/.ssh/config aliases, saved connections, tests and
//! diagnostics. Tests are real: the remote test calls the gateway's
//! `/api/status`, the SSH test runs `ssh` and asks the remote `hermes --version`.
use super::{Hermes, Message, credential_files, gateway_oauth::{self, Status}, settings, ui};
use crate::appearance::text;
use iced::{Alignment, Color, Element, Fill, Length, Task, widget::{Space, button, column, container, pick_list, row, text_input}};
use hermes_engine::secret;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Mode { #[default] Local, Remote, Cloud, Ssh }

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Ssh { pub host: String, pub user: String, pub port: String, pub key: String, pub hermes_path: String, pub profile: String }

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Saved { pub name: String, pub mode: Mode, pub url: String, pub ssh: Ssh, pub tls_ca: String }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Config { pub mode: Mode, pub url: String, pub ssh: Ssh, pub saved: Vec<Saved>, pub tls_ca: String }

#[derive(Clone, Debug)]
pub(super) enum Action {
    Mode(Mode), Url(String), Token(String), TlsCa(String), Host(String), User(String), Port(String), Key(String), HermesPath(String), RemoteProfile(String),
    Save, TestRemote, TestSsh, ConnectSsh, SshConnected(uuid::Uuid, Result<super::ssh_tunnel::Tunnel, String>), DisconnectSsh, Tested(u64, Result<String, String>), SaveAs(String), SaveNamed, UseSaved(usize), ConnectSaved(usize), DisconnectSaved(usize), ConnectedSaved(String, String, Result<(), String>), RemoveSaved(usize), OpenLogs,
    GatewaySignIn(String), GatewaySignedIn(uuid::Uuid, String, Result<(), String>), GatewaySignOut, GatewaySignedOut(String, Result<(), String>), CopyEnrollmentCode, HandoffUri(String), HandoffApprove, HandoffApproved(String, Result<(), String>), AskResetGatewaySignIns(bool), ResetUnreadableGatewaySignIns,
    CloudDiscover(Option<String>), CloudLoaded(u64, Result<hermes_engine::portal::CloudDiscovery, String>), CloudConnect(String), StockProfile(String),
    ProviderLoad, ProviderLoaded(u64, Result<serde_json::Value, String>),
    ProviderBaseUrl(String), ProviderModel(String), ProviderApiKey(String),
    ProviderSave, ProviderSaved(u64, Result<serde_json::Value, String>),
}

#[derive(Clone)]
pub(super) struct ProviderForm {
    base_url: String,
    model: String,
    api_key: String,
    kind: hermes_engine::ProviderKind,
    protocol: Option<String>,
    api_base_url: Option<String>,
    reasoning_field: Option<String>,
    reasoning_efforts: Vec<String>,
    zdr: bool,
    has_key: bool,
    source: String,
    loading: bool,
    saving: bool,
    result: Option<Result<String, String>>,
}

impl Default for ProviderForm {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            model: String::new(),
            api_key: String::new(),
            kind: hermes_engine::ProviderKind::default(),
            protocol: None,
            api_base_url: None,
            reasoning_field: None,
            reasoning_efforts: Vec::new(),
            // Command Code's ZDR starts on for a new endpoint.
            zdr: true,
            has_key: false,
            source: String::new(),
            loading: false,
            saving: false,
            result: None,
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    pub config: Config,
    /// The tab currently viewed/edited in Settings › Gateways. Browsing Remote,
    /// Hermes Cloud, or SSH updates this without changing the live `config.mode`
    /// until the user saves, connects, or switches back to Local.
    selected_mode: Mode,
    draft_url: String,
    draft_ssh: Ssh,
    draft_tls_ca: String,
    route_attempt: Option<uuid::Uuid>,
    token: String, has_token: bool, name: String, dirty: bool,
    testing: bool, revision: u64, result: Option<Result<String, String>>, aliases: Vec<String>,
    /// The live SSH tunnel; chats run through it while it is up.
    pub tunnel: Option<super::ssh_tunnel::Tunnel>, connecting: bool,
    signing_in: bool, confirm_reset: bool, pub(super) handoff_uri: String,
    pending_enrollment: Option<(String, String)>,
    cloud: Option<Result<hermes_engine::portal::CloudDiscovery, String>>, cloud_loading: bool, cloud_org: Option<String>,
    pub stock_profiles: Vec<super::remote::StockProfile>,
    stock_profile: Option<String>,
    provider: ProviderForm, provider_revision: u64,
}

fn path(root: &Path) -> PathBuf { root.join("connection.json") }
fn token_path(root: &Path, base: &str) -> PathBuf {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let digest = ring::digest::digest(&ring::digest::SHA256, base.trim().trim_end_matches('/').as_bytes());
    root.join("connection-tokens").join(URL_SAFE_NO_PAD.encode(digest.as_ref()))
}

/// The pasted session token; empty when there is none.
pub(super) fn saved_token(root: &Path, base: &str) -> Result<String, String> {
    match std::fs::read_to_string(token_path(root, base)) {
        Ok(text) => secret::unseal(text.trim()).map_err(|e| format!("{e:#}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error.to_string()),
    }
}
fn save_token(root: &Path, base: &str, token: &str) -> Result<(), String> {
    let path = token_path(root, base);
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    secret::prepare(root);
    let _lock = credential_files::lock(&path)?;
    let sealed = secret::seal(root, token).map_err(|e| format!("{e:#}"))?;
    credential_files::replace(&path, sealed.as_bytes())
}
#[cfg(test)]
pub(super) fn save_test_token(root: &Path, base: &str, token: &str) -> Result<(), String> { save_token(root, base, token) }

fn delete_token(root: &Path, base: &str) -> Result<(), String> {
    let path = token_path(root, base);
    std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let _lock = credential_files::lock(&path)?;
    credential_files::remove(&path)
}

fn migrate_token(root: &Path) -> Result<(), String> {
    let path = root.join("connection-token");
    if std::fs::read_to_string(&path).is_ok_and(|token| !token.trim().is_empty() && !secret::is_sealed(token.trim())) {
        secret::prepare(root);
    }
    let _lock = credential_files::lock(&path)?;
    let token = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
    };
    let token = token.trim();
    if !token.is_empty() && !secret::is_sealed(token) {
        let sealed = secret::seal(root, token).map_err(|e| format!("{e:#}"))?;
        if secret::is_sealed(&sealed) {
            credential_files::replace(&path, sealed.as_bytes())?;
        }
    }
    Ok(())
}

impl State {
    /// Switch the agent a stock host's socket addresses. The caller rebuilds the route, which
    /// reconnects and lists that agent's own chats.
    pub fn select_agent(&mut self, profile: &str) {
        if self.stock_profiles.iter().any(|candidate| candidate.name == profile) {
            self.stock_profile = Some(profile.to_owned());
        }
    }
    pub fn stock_profile(&self) -> &str {
        self.stock_profile.as_deref().unwrap_or("default")
    }

    pub fn load(root: &Path) -> Self {
        // Protect a token saved by a version that stored it as text.
        let _ = migrate_token(root);
        let config: Config = std::fs::read(path(root)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // Bind the legacy single token only to the endpoint selected by that version.
        let legacy = root.join("connection-token");
        if !config.url.trim().is_empty() && legacy.is_file() {
            if let Ok(_lock) = credential_files::lock(&legacy) {
                let destination = token_path(root, &config.url);
                if !destination.exists() && let Ok(bytes) = std::fs::read(&legacy) {
                    let _ = std::fs::create_dir_all(destination.parent().unwrap());
                    if credential_files::replace(&destination, &bytes).is_ok() { let _ = credential_files::remove(&legacy); }
                }
                if legacy.exists() && destination.exists() { let _ = credential_files::remove(&legacy); }
                // Never reinterpret an unmigrated token as belonging to a later selection.
                if legacy.exists() { let _ = std::fs::rename(&legacy, root.join("connection-token.unmigrated")); }
            }
        } else if legacy.is_file() && let Ok(_lock) = credential_files::lock(&legacy) {
            let _ = std::fs::rename(&legacy, root.join("connection-token.unmigrated"));
        }
        let has_token = token_path(root, &config.url).is_file();
        let selected_mode = config.mode;
        let draft_url = config.url.clone();
        let draft_ssh = config.ssh.clone();
        let draft_tls_ca = config.tls_ca.clone();
        Self {
            config,
            selected_mode,
            draft_url,
            draft_ssh,
            draft_tls_ca,
            has_token,
            aliases: ssh_aliases(),
            handoff_uri: std::env::args().find(|a| a.starts_with("mercury://gateway-sign-in?")).unwrap_or_default(),
            ..Default::default()
        }
    }
    fn select_mode(&mut self, root: &Path, mode: Mode) {
        self.cancel_attempt();
        self.selected_mode = mode;
        self.result = None;
        if mode == Mode::Local {
            if self.config.mode != Mode::Local {
                let config = Config { mode: Mode::Local, ..self.config.clone() };
                self.result = Some(self.install_config(root, config).map(|_| "Using local gateway on this computer.".into()));
            } else {
                self.dirty = false;
            }
        } else {
            self.dirty = self.dirty || mode != self.config.mode;
        }
    }
    fn save_selected(&mut self, root: &Path) -> Result<String, String> {
        if self.selected_mode == Mode::Remote && self.draft_url.trim().is_empty() {
            return Err("Enter a remote URL before saving.".into());
        }
        if self.selected_mode == Mode::Ssh {
            super::ssh_tunnel::profile_flag(&self.draft_ssh.profile)?;
        }
        if !self.token.trim().is_empty() {
            save_token(root, &self.draft_url, self.token.trim())?;
            self.token.clear();
            self.has_token = true;
            self.clear_stock_profiles();
        }
        let config = Config {
            mode: self.selected_mode,
            url: self.draft_url.clone(),
            ssh: self.draft_ssh.clone(),
            tls_ca: self.draft_tls_ca.clone(),
            ..self.config.clone()
        };
        self.install_config(root, config)?;
        self.dirty = false;
        Ok("Saved for the next restart.".into())
    }
    fn install_config(&mut self, root: &Path, config: Config) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(&config).map_err(|e| e.to_string())?;
        credential_files::replace(&path(root), &bytes)?;
        if (config.mode != Mode::Ssh || config.ssh != self.config.ssh)
            && let Some(tunnel) = self.tunnel.take()
        {
            std::thread::spawn(move || tunnel.close());
        }
        if (&config.mode, &config.url) != (&self.config.mode, &self.config.url) {
            self.clear_stock_profiles();
        }
        self.config = config;
        Ok(())
    }
    fn clear_stock_profiles(&mut self) {
        self.stock_profiles.clear();
        self.stock_profile = None;
    }
    fn start_attempt(&mut self) -> uuid::Uuid {
        self.cancel_attempt();
        let id = uuid::Uuid::new_v4();
        self.route_attempt = Some(id);
        id
    }
    fn cancel_attempt(&mut self) {
        self.route_attempt = None;
        self.signing_in = false;
        self.connecting = false;
    }
}

/// `Host` aliases from ~/.ssh/config, skipping wildcard patterns.
fn ssh_aliases() -> Vec<String> {
    let Some(home) = std::env::var_os("HOME") else { return vec![] };
    let Ok(text) = std::fs::read_to_string(Path::new(&home).join(".ssh/config")) else { return vec![] };
    let mut out: Vec<String> = text.lines().filter_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix("Host ").or_else(|| line.strip_prefix("Host\t"))?;
        Some(rest.split_whitespace().filter(|h| !h.contains(['*', '?', '!'])).map(str::to_owned).collect::<Vec<_>>())
    }).flatten().collect();
    out.sort(); out.dedup(); out
}

/// A browser sign-in link: the gateway the request belongs to, and the request itself.
struct Handoff {
    gateway: String,
    request: String,
}

impl Handoff {
    /// Whether the Remote URL field already names this gateway. Approval does not
    /// depend on it; only the connection this desktop opens does.
    fn is_for(&self, selected: &str) -> bool {
        self.gateway == selected.trim().trim_end_matches('/')
    }
}

const NOT_A_SIGN_IN_LINK: &str = "That is not a Mercury sign-in link. Copy the whole mercury://gateway-sign-in link from the browser.";

/// Reads the link the gateway's sign-in page hands out. Browsers and chat clients
/// re-serialize it, so an empty path ("/"), an empty fragment ("#") and surrounding
/// whitespace all describe the same request.
fn parse_handoff(uri: &str) -> Result<Handoff, String> {
    let url = reqwest::Url::parse(uri.trim()).map_err(|_| NOT_A_SIGN_IN_LINK.to_owned())?;
    if !matches!(
        (url.scheme(), url.host_str(), url.path(), url.fragment()),
        ("mercury", Some("gateway-sign-in"), "" | "/", None | Some(""))
    ) {
        return Err(NOT_A_SIGN_IN_LINK.into());
    }
    let (mut gateway, mut request) = (None, None);
    for (name, value) in url.query_pairs() {
        let slot = match name.as_ref() {
            "gateway" => &mut gateway,
            "request" => &mut request,
            _ => return Err(NOT_A_SIGN_IN_LINK.into()),
        };
        if slot.replace(value.into_owned()).is_some() { return Err(NOT_A_SIGN_IN_LINK.into()); }
    }
    let gateway = gateway.ok_or("The link names no gateway.")?.trim().trim_end_matches('/').to_owned();
    let request = request.ok_or("The link carries no request.")?;
    // Approving spends this desktop's sign-in for that gateway, so the link may only
    // name an address such a sign-in could have been saved for.
    let address = reqwest::Url::parse(&gateway).map_err(|_| "The link's gateway is not an address.".to_owned())?;
    if !matches!(
        (address.scheme(), address.host_str()),
        ("https", _) | ("http", Some("localhost" | "127.0.0.1" | "[::1]"))
    ) {
        return Err("The link's gateway is not an HTTPS address.".into());
    }
    if request.len() < 8 || !request.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
        return Err("The link's request identifier is not valid.".into());
    }
    Ok(Handoff { gateway, request })
}

/// GET {url}/api/status with the saved session token (fetchConnectionStatus).
async fn test_remote(url: String, token: String, tls_ca: String) -> Result<String, String> {
    let base = url.trim().trim_end_matches('/').to_owned();
    if base.is_empty() { return Err("Enter a remote URL first.".into()); }
    let parsed = reqwest::Url::parse(&base).map_err(|_| "That URL is not valid.".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") { return Err("Use an https:// URL.".into()); }
    let loopback = parsed.host_str().is_some_and(|host| matches!(host, "localhost" | "127.0.0.1" | "[::1]"));
    if parsed.scheme() == "http" && !loopback {
        return Err("Use an https:// URL for a remote gateway.".into());
    }
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(8));
    if !tls_ca.trim().is_empty() {
        let pem = std::fs::read(tls_ca.trim()).map_err(|e| format!("Could not read the CA certificate: {e}"))?;
        for cert in reqwest::Certificate::from_pem_bundle(&pem).map_err(|_| "Could not parse the CA certificate".to_owned())? {
            builder = builder.add_root_certificate(cert);
        }
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let mut request = client.get(format!("{base}/api/status"));
    if !token.trim().is_empty() { request = request.bearer_auth(token.trim()); }
    let response = request.send().await.map_err(|e| if e.is_timeout() { "The gateway did not answer within 8 seconds.".to_owned() } else { "Could not reach that gateway.".to_owned() })?;
    match response.status().as_u16() {
        401 | 403 => return Err("The gateway refused this token. Sign in again or paste a new session token.".into()),
        s if s >= 400 => return Err(format!("The gateway answered HTTP {s}.")),
        _ => {}
    }
    let body: serde_json::Value = response.json().await.unwrap_or_default();
    let version = body["version"].as_str().or_else(|| body["hermes_version"].as_str()).unwrap_or_default();
    Ok(format!("Connected to {base}{}", if version.is_empty() { String::new() } else { format!(" · Hermes {version}") }))
}

fn provider_set_body(form: &ProviderForm) -> serde_json::Value {
    let mut body = serde_json::json!({
        "base_url": form.base_url.trim(),
        "model": form.model.trim(),
        "kind": form.kind,
    });
    if form.kind.uses_catalog_route() {
        if let Some(protocol) = form.protocol.as_deref() {
            body["protocol"] = serde_json::json!(protocol);
        }
        if let Some(api_base_url) = form.api_base_url.as_deref() {
            body["api_base_url"] = serde_json::json!(api_base_url);
        }
        if let Some(reasoning_field) = form.reasoning_field.as_deref() {
            body["reasoning_field"] = serde_json::json!(reasoning_field);
        }
        if !form.reasoning_efforts.is_empty() {
            body["reasoning_efforts"] = serde_json::json!(form.reasoning_efforts);
        }
        if form.kind.is_commandcode() {
            body["zdr"] = serde_json::json!(form.zdr);
        }
    }
    if !form.api_key.trim().is_empty() {
        body["api_key"] = serde_json::json!(form.api_key.trim());
    }
    body
}

fn provider_status(form: &mut ProviderForm, value: &serde_json::Value, note: &str) {
    form.base_url = value["base_url"].as_str().unwrap_or_default().to_owned();
    form.model = value["model"].as_str().unwrap_or_default().to_owned();
    form.kind = serde_json::from_value(value["kind"].clone()).unwrap_or_default();
    form.protocol = value["protocol"].as_str().map(str::to_owned);
    form.api_base_url = value["api_base_url"].as_str().map(str::to_owned);
    form.reasoning_field = value["reasoning_field"].as_str().map(str::to_owned);
    form.reasoning_efforts = value["reasoning_efforts"].as_array()
        .map(|efforts| efforts.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    // ZDR defaults on for a new endpoint; take the gateway's reported value when present.
    form.zdr = value["zdr"].as_bool().unwrap_or(true);
    form.has_key = value["has_key"].as_bool().unwrap_or(false);
    form.source = value["source"].as_str().unwrap_or_default().to_owned();
    form.api_key.clear();
    form.result = Some(Ok(note.to_owned()));
}

/// The remote probe. The Hermes path is quoted as the tunnel launch quotes it, so the probe tests
/// the same command: a path with spaces works, and nothing in it runs as another command.
fn probe_script(hermes_path: &str) -> String {
    let hermes = if hermes_path.trim().is_empty() { "\"$(command -v hermes || echo $HOME/.local/bin/hermes)\"".to_owned() } else { super::ssh_tunnel::quoted(hermes_path.trim()) };
    format!("uname -sm; {hermes} --version 2>&1 | head -1")
}

/// ssh into the host and look for Hermes, like the desktop's SSH probe.
fn test_ssh(ssh: Ssh) -> Result<String, String> {
    let host = ssh.host.trim();
    if host.is_empty() { return Err("Enter an SSH host before connecting.".into()); }
    if host.starts_with('-') || ssh.user.starts_with('-') { return Err("That host is not valid.".into()); }
    let target = if ssh.user.trim().is_empty() { host.to_owned() } else { format!("{}@{host}", ssh.user.trim()) };

    let mut command = std::process::Command::new("ssh");
    command.args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=8", "-o", "StrictHostKeyChecking=accept-new"]);
    if !ssh.port.trim().is_empty() { command.args(["-p", ssh.port.trim()]); }
    if !ssh.key.trim().is_empty() { command.args(["-i", ssh.key.trim()]); }
    command.arg("--").arg(&target).arg(probe_script(&ssh.hermes_path));
    let output = command.output().map_err(|_| "ssh is not available on this computer.".to_owned())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() && stdout.trim().is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        return Err(if stderr.contains("timed out") { "SSH connection timed out. The host may be unreachable or asleep.".into() }
            else if stderr.contains("permission denied") { "The host refused this key. Check the user and identity file.".into() }
            else { "Could not reach that host over SSH. Check the host, port, and your network.".into() });
    }
    let mut lines = stdout.lines();
    let platform = lines.next().unwrap_or("unknown").trim().to_owned();
    let version = lines.next().unwrap_or_default().trim();
    if version.is_empty() || version.contains("not found") || version.contains("No such file") {
        return Err(format!("Reachable: {host} ({platform}), but Hermes was not found. Set the Hermes path."));
    }
    Ok(format!("Reachable: {host} ({platform}) — Hermes found · {version}"))
}

pub(super) fn update(app: &mut Hermes, action: Action) -> Task<Message> {
    let Some(root) = app.library.as_ref().map(|l| l.root().to_owned()) else { return Task::none() };
    if let Action::ConnectSaved(index) = action {
        let Some(saved) = app.connections.config.saved.get(index).cloned() else { return Task::none() };
        if saved.mode != Mode::Remote { app.connections.result = Some(Err("Connect this gateway from its connection settings.".into())); return Task::none(); }
        let route = match super::remote::Route::remote(&root, &saved.url, &saved.tls_ca) {
            Ok(route) => route,
            Err(error) => { app.connections.result = Some(Err(error)); return Task::none(); }
        };
        let binding = route.view_key().unwrap_or_default();
        let conn = app.pooled_gateway(root, route);
        let name = saved.name;
        return Task::perform(async move { conn.request("session.list", serde_json::json!({"scope":"stored","limit":1})).await.map(|_| ()) }, move |result| Message::Connection(Action::ConnectedSaved(name.clone(), binding.clone(), result)));
    }
    if let Action::DisconnectSaved(index) = action {
        if let Some(saved) = app.connections.config.saved.get(index).cloned() {
            let routes: Vec<_> = app.gateway_pool.keys().filter(|route| matches!(route, super::remote::Route::Remote { origin, .. } if origin == saved.url.trim().trim_end_matches('/'))).cloned().collect();
            for route in routes { if let Err(error) = app.disconnect_gateway(&route) { app.connections.result = Some(Err(error)); return Task::none(); } }
            app.connections.result = Some(Ok(format!("Disconnected “{}”.", saved.name)));
        }
        return Task::none();
    }
    if let Action::ConnectedSaved(_, binding, Err(error)) = &action && gateway_oauth::expired(error) {
        if let Some(route) = app.gateway_pool.keys().find(|route| route.view_key().as_ref() == Some(binding)).cloned() {
            return app.gateway_policy(route, true);
        }
    }
    let provider_connection = matches!(&action, Action::ProviderLoad | Action::ProviderSave)
        .then(|| app.chat_connection());
    let state = &mut app.connections;
    let mut changed = true;
    let mut refresh_chat = false;
    let mut tls_origin: Option<String> = None;
    match action {
        Action::Mode(mode) => {
            changed = false;
            state.provider = ProviderForm::default();
            state.select_mode(&root, mode);
            if mode == Mode::Cloud && app.portal_connected && state.cloud.is_none() && !state.cloud_loading { let org = state.cloud_org.clone(); return update(app, Action::CloudDiscover(org)); }
        }
        Action::CloudDiscover(org) => {
            state.revision = state.revision.wrapping_add(1); state.cloud_loading = true; state.cloud_org = org.clone();
            let revision = state.revision;
            return Task::perform(async move { hermes_engine::portal::cloud_agents(org.as_deref()).await.map_err(|e| format!("{e:#}")) },
                move |result| Message::Connection(Action::CloudLoaded(revision, result)));
        }
        Action::CloudLoaded(revision, result) if revision == state.revision => {
            changed = false;
            state.cloud_loading = false;
            if let Ok(hermes_engine::portal::CloudDiscovery::Agents { org: Some(org), .. }) = &result { state.cloud_org = Some(org.clone()); }
            state.cloud = Some(result);
        }
        Action::CloudLoaded(..) => changed = false,
        Action::StockProfile(profile) => {
            if state.stock_profiles.iter().any(|candidate| candidate.name == profile) {
                state.stock_profile = Some(profile);
            }
            return Task::none();
        }
        Action::CloudConnect(url) | Action::GatewaySignIn(url) => {
            // An agent's gateway is a remote gateway: point Remote at it and sign in
            // with its native OAuth flow (one browser approval, then it is silent).
            let attempt = state.start_attempt();
            state.selected_mode = Mode::Remote;
            state.draft_url = url.clone();
            state.signing_in = true;
            state.pending_enrollment = None;
            state.result = Some(Ok("Approve the sign-in in your browser…".into()));
            let (root, target) = (root.clone(), url.clone());
            return Task::perform(async move {
                let status = gateway_oauth::flows(&target).await?;
                let flows = status["auth_flows"].as_array();
                if flows.is_some_and(|f| f.iter().any(|v| v == "mercury_oauth")) { gateway_oauth::mercury_sign_in(root, target, None, false).await }
                else if flows.is_some_and(|f| f.iter().any(|v| v == "native_pkce")) { gateway_oauth::sign_in(root, target).await }
                else { Err("NO_NATIVE".to_owned()) }
            }, move |r| Message::Connection(Action::GatewaySignedIn(attempt, url.clone(), r)));
        }
        Action::GatewaySignedIn(attempt, url, result) => {
            if state.route_attempt != Some(attempt) { return Task::none(); }
            state.cancel_attempt();
            changed = false;
            state.result = Some(match result {
                Ok(()) => delete_token(&root, &url).and_then(|()| {
                    state.token.clear();
                    state.has_token = false;
                    state.clear_stock_profiles();
                    state.save_selected(&root).map(|_| format!("Signed in to {url}."))
                }),
                Err(e) if e.starts_with("TEAM_REQUEST:") => {
                    state.pending_enrollment=Some((url.clone(), e["TEAM_REQUEST:".len()..].to_owned()));
                    Err("This account needs approval. Copy the enrollment code for a gateway administrator, then sign in again after approval.".into())
                }
                Err(e) if e == "NO_NATIVE" => { state.dirty = true; let _ = super::open_url(&url);
                    Err("This gateway has no browser sign-in. Paste the session token from its dashboard, then Save.".into()) }
                Err(e) => Err(e),
            });
        }
        Action::GatewaySignOut => {
            let url = state.draft_url.clone();
            return Task::perform({ let url = url.clone(); async move { gateway_oauth::sign_out(&root, &url).await } }, move |r| Message::Connection(Action::GatewaySignedOut(url.clone(), r)));
        }
        Action::GatewaySignedOut(url, result) => {
            changed = false;
            if result.is_ok() && url.trim().trim_end_matches('/') == state.config.url.trim().trim_end_matches('/') {
                state.clear_stock_profiles();
            }
            state.result = Some(result.map(|_| "Signed out of this gateway.".into()));
        }
        Action::CopyEnrollmentCode => {
            if let Some((url, code))=&state.pending_enrollment && url.trim().trim_end_matches('/')==state.config.url.trim().trim_end_matches('/') { return iced::clipboard::write(code.clone()); }
            return Task::none();
        }
        Action::HandoffUri(uri) => { state.handoff_uri = uri; changed = false; }
        Action::HandoffApprove => {
            let handoff = match parse_handoff(&state.handoff_uri) { Ok(handoff) => handoff, Err(error) => { state.result = Some(Err(error)); return Task::none(); } };
            // The link names the gateway and the request, so approve them there. The Remote
            // URL field only decides which connection this desktop opens afterwards.
            let (root, gateway, request) = (root.clone(), handoff.gateway, handoff.request);
            state.result = Some(Ok("Approving the browser sign-in…".into()));
            let done = gateway.clone();
            return Task::perform(async move { gateway_oauth::approve_handoff(&root, &gateway, &request).await },
                move |result| Message::Connection(Action::HandoffApproved(done.clone(), result)));
        }
        Action::HandoffApproved(gateway, result) => {
            changed = false;
            state.result = Some(result.map(|_| format!("Approved the browser sign-in for {gateway}.")));
            if state.result.as_ref().is_some_and(Result::is_ok) { state.handoff_uri.clear(); }
        }
        Action::AskResetGatewaySignIns(ask) => { state.confirm_reset = ask; changed = false; }
        Action::ResetUnreadableGatewaySignIns => {
            changed = false;
            state.confirm_reset = false;
            state.result = Some(gateway_oauth::reset_unreadable(&root)
                .map(|_| "Saved gateway sign-ins were reset. Sign in again with your browser.".into()));
        }
        Action::Url(v) => { if state.draft_url != v { state.token.clear(); } state.draft_url = v; state.has_token = token_path(&root, &state.draft_url).is_file(); }
        Action::Token(v) => state.token = v,
        Action::TlsCa(v) => state.draft_tls_ca = v,
        Action::Host(v) => state.draft_ssh.host = if v == "Custom (enter manually)…" { String::new() } else { v },
        Action::User(v) => state.draft_ssh.user = v,
        Action::Port(v) => state.draft_ssh.port = v.chars().filter(char::is_ascii_digit).take(5).collect(),
        Action::Key(v) => state.draft_ssh.key = v,
        Action::HermesPath(v) => state.draft_ssh.hermes_path = v,
        Action::RemoteProfile(v) => state.draft_ssh.profile = v,
        Action::SaveAs(v) => { state.name = v; changed = false; }
        Action::Save => {
            changed = false;
            state.cancel_attempt();
            state.result = Some(state.save_selected(&root));
        }
        Action::SaveNamed => {
            changed = false;
            let name = state.name.trim().to_owned();
            if name.is_empty() { state.result = Some(Err("Name this connection first.".into())); return Task::none(); }
            if state.selected_mode == Mode::Ssh
                && let Err(error) = super::ssh_tunnel::profile_flag(&state.draft_ssh.profile)
            {
                state.result = Some(Err(error));
                return Task::none();
            }
            let entry = Saved { name: name.clone(), mode: state.selected_mode, url: state.draft_url.clone(), ssh: state.draft_ssh.clone(), tls_ca: state.draft_tls_ca.clone() };
            let mut config = state.config.clone();
            config.saved.retain(|s| s.name != name);
            config.saved.push(entry);
            state.result = Some(state.install_config(&root, config).map(|_| {
                state.name.clear();
                format!("Saved “{name}”.")
            }));
        }
        Action::UseSaved(i) => if let Some(saved) = state.config.saved.get(i).cloned() {
            state.cancel_attempt();
            state.selected_mode = saved.mode;
            state.draft_url = saved.url;
            state.draft_ssh = saved.ssh;
            state.draft_tls_ca = saved.tls_ca;
            state.provider = ProviderForm::default();
            state.token.clear();
            state.has_token = token_path(&root, &state.draft_url).is_file();
            state.result = Some(state.save_selected(&root).map(|_| format!("Using “{}”.", saved.name)));
            changed = false;
        },
        Action::ConnectedSaved(name, _, result) => {
            changed = false;
            if let Err(error) = &result
                && let Some(origin) = error.strip_prefix("TLS_CERT_REQUIRED:")
            {
                tls_origin = Some(origin.to_owned());
            }
            state.result = Some(result.map(|_| format!("Connected to “{name}”.")));
        }
        Action::ConnectSaved(_) | Action::DisconnectSaved(_) => unreachable!(),
        Action::RemoveSaved(i) => {
            changed = false;
            let mut config = state.config.clone();
            if i < config.saved.len() {
                config.saved.remove(i);
                state.result = Some(state.install_config(&root, config).map(|_| "Removed.".into()));
            }
        }
        Action::TestRemote => {
            let token = if state.token.trim().is_empty() {
                match saved_token(&root, &state.draft_url) {
                    Ok(token) => token,
                    Err(error) => { state.result = Some(Err(error)); return Task::none(); }
                }
            } else {
                state.token.clone()
            };
            state.revision += 1; let rev = state.revision; state.testing = true; state.result = None;
            let url = state.draft_url.clone();
            let tls_ca = state.draft_tls_ca.clone();
            return Task::perform(test_remote(url, token, tls_ca), move |r| Message::Connection(Action::Tested(rev, r)));
        }
        Action::TestSsh => {
            state.revision += 1; let rev = state.revision; state.testing = true; state.result = None;
            let ssh = state.draft_ssh.clone();
            return Task::perform(async move { tokio::task::spawn_blocking(move || test_ssh(ssh)).await.map_err(|e| e.to_string()).and_then(|r| r) },
                move |r| Message::Connection(Action::Tested(rev, r)));
        }
        Action::ConnectSsh => {
            let attempt = state.start_attempt();
            state.selected_mode = Mode::Ssh;
            state.connecting = true;
            state.result = Some(Ok("Starting Hermes on the remote machine…".into()));
            let ssh = state.draft_ssh.clone();
            return Task::perform(async move { tokio::task::spawn_blocking(move || super::ssh_tunnel::connect(&root, ssh)).await.map_err(|e| e.to_string()).and_then(|r| r) },
                move |r| Message::Connection(Action::SshConnected(attempt, r)));
        }
        Action::SshConnected(attempt, result) => {
            changed = false;
            if state.route_attempt == Some(attempt) {
                state.cancel_attempt();
                state.result = Some(match result {
                    Ok(tunnel) => match state.save_selected(&root) {
                        Ok(_) => {
                            let message = format!("Connected to {}. New messages run there.", tunnel.host);
                            if let Some(previous) = state.tunnel.replace(tunnel) {
                                std::thread::spawn(move || previous.close());
                            }
                            Ok(message)
                        }
                        Err(error) => {
                            std::thread::spawn(move || tunnel.close());
                            Err(error)
                        }
                    },
                    Err(error) => Err(error),
                });
            } else if let Ok(tunnel) = result {
                std::thread::spawn(move || tunnel.close());
            }
        }
        Action::DisconnectSsh => {
            changed = false;
            state.select_mode(&root, Mode::Local);
        }
        Action::Tested(rev, result) => { changed = false; if rev == state.revision { state.testing = false; state.result = Some(result); } }
        Action::ProviderLoad => {
            let conn = match provider_connection {
                Some(Ok(conn)) => conn,
                Some(Err(error)) => { state.provider.result = Some(Err(error)); return Task::none(); }
                None => { state.provider.result = Some(Err("Open a gateway connection first.".into())); return Task::none(); }
            };
            state.provider_revision = state.provider_revision.wrapping_add(1);
            let revision = state.provider_revision;
            state.provider.loading = true;
            state.provider.result = None;
            return Task::perform(async move { conn.request("provider.get", serde_json::json!({})).await },
                move |result| Message::Connection(Action::ProviderLoaded(revision, result)));
        }
        Action::ProviderLoaded(revision, result) if revision == state.provider_revision => {
            changed = false;
            state.provider.loading = false;
            match result {
                Ok(value) => provider_status(&mut state.provider, &value, "Loaded the gateway provider."),
                Err(error) => {
                    if let Some((_, origin)) = error.split_once("TLS_CERT_REQUIRED:") {
                        tls_origin = Some(origin.trim().to_owned());
                    }
                    state.provider.result = Some(Err(error));
                }
            }
        }
        Action::ProviderLoaded(..) => {}
        Action::ProviderBaseUrl(value) => { changed = false; state.provider.base_url = value; state.provider.protocol = None; state.provider.api_base_url = None; state.provider.reasoning_field = None; state.provider.reasoning_efforts.clear(); state.provider.result = None; }
        Action::ProviderModel(value) => { changed = false; state.provider.model = value; state.provider.protocol = None; state.provider.api_base_url = None; state.provider.reasoning_field = None; state.provider.reasoning_efforts.clear(); state.provider.result = None; }
        Action::ProviderApiKey(value) => { changed = false; state.provider.api_key = value; }
        Action::ProviderSave => {
            let conn = match provider_connection {
                Some(Ok(conn)) => conn,
                Some(Err(error)) => { state.provider.result = Some(Err(error)); return Task::none(); }
                None => { state.provider.result = Some(Err("Open a gateway connection first.".into())); return Task::none(); }
            };
            let base_url = state.provider.base_url.trim().to_owned();
            let model = state.provider.model.trim().to_owned();
            if base_url.is_empty() || model.is_empty() {
                state.provider.result = Some(Err("Enter a provider URL and model first.".into()));
                return Task::none();
            }
            let body = provider_set_body(&state.provider);
            state.provider_revision = state.provider_revision.wrapping_add(1);
            let revision = state.provider_revision;
            state.provider.saving = true;
            state.provider.result = None;
            return Task::perform(async move { conn.request("provider.set", body).await },
                move |result| Message::Connection(Action::ProviderSaved(revision, result)));
        }
        Action::ProviderSaved(revision, result) if revision == state.provider_revision => {
            changed = false;
            state.provider.saving = false;
            match result {
                Ok(value) => {
                    provider_status(&mut state.provider, &value, "Provider saved. The next turn uses it.");
                    refresh_chat = true;
                }
                Err(error) => {
                    if let Some((_, origin)) = error.split_once("TLS_CERT_REQUIRED:") {
                        tls_origin = Some(origin.trim().to_owned());
                    }
                    state.provider.result = Some(Err(error));
                }
            }
        }
        Action::ProviderSaved(..) => {}
        Action::OpenLogs => {
            changed = false;
            let opener = if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
            if let Err(e) = std::process::Command::new(opener).arg(&root).spawn() { state.result = Some(Err(format!("Could not open the folder: {e}"))); }
        }
    }
    if changed {
        state.cancel_attempt();
        state.dirty = true;
    }
    if let Some(origin) = tls_origin {
        if let Some(prompt) = crate::tls_prompt::load(&root, &origin) {
            app.tls_prompt = Some(prompt);
            state.provider.result = None;
        }
    }
    if refresh_chat { return app.refresh_gateway_chat(); }
    Task::none()
}

fn segment<'a>(label: &'static str, active: bool, message: Message, p: ui::Palette) -> Element<'a, Message> {
    button(container(text(label).size(13)).center_x(Fill)).width(Fill).padding([7, 10]).on_press(message)
        .style(move |_, status| button::Style {
            background: Some(if active { p.ink(0.10) } else if status == button::Status::Hovered { p.ink(0.04) } else { Color::TRANSPARENT }.into()),
            text_color: if active { p.foreground } else { p.muted }, border: iced::Border { radius: 3.0.into(), ..Default::default() }, ..Default::default() }).into()
}

fn provider_card(state: &State, dark: bool) -> Element<'_, Message> {
    let p = ui::palette(dark);
    let form = &state.provider;
    let key_hint = if form.has_key { "saved · paste to replace" } else { "Paste API key" };
    let field = |placeholder: &'static str, value: &str, action: fn(String) -> Action| -> Element<'_, Message> {
        text_input(placeholder, value).size(13).padding([7, 10]).width(280)
            .style(settings::field_style(dark)).on_input(move |v| Message::Connection(action(v))).into()
    };
    let rows = vec![
        settings::card_row("Provider base URL", "The endpoint the remote gateway uses for model calls. HTTPS, or HTTP on loopback.",
            field("https://api.example.com/v1", &form.base_url, Action::ProviderBaseUrl), dark),
        settings::card_row("Model", "The default model for new and idle remote sessions.",
            field("model-id", &form.model, Action::ProviderModel), dark),
        settings::card_row("API key", "Stored on the remote gateway and never returned. Leave blank to keep the saved key.",
            text_input(key_hint, &form.api_key).secure(true).size(13).padding([7, 10]).width(280)
                .style(settings::field_style(dark)).on_input(|v| Message::Connection(Action::ProviderApiKey(v))).into(), dark),
    ];
    let busy = form.loading || form.saving;
    let controls = row![
        button(text(if form.loading { "Loading…" } else { "Load" }).size(12)).padding([5, 10]).style(ui::quiet_button)
            .on_press_maybe((!busy).then_some(Message::Connection(Action::ProviderLoad))),
        button(text(if form.saving { "Saving…" } else { "Save provider" }).size(12)).padding([5, 12])
            .on_press_maybe((!busy).then_some(Message::Connection(Action::ProviderSave))),
    ].spacing(8).align_y(Alignment::Center);
    let mut card = column![
        settings::section_title("Remote provider", dark),
        settings::card(rows, dark),
        controls,
    ].spacing(8);
    if let Some(result) = &form.result {
        card = card.push(text(match result { Ok(message) | Err(message) => message.as_str() }).size(12)
            .color(if result.is_ok() { p.accent } else { Color::from_rgb8(232, 98, 98) }));
    } else if !form.source.is_empty() {
        let source = if form.source == "profile" { "saved profile" } else { &form.source };
        card = card.push(text(format!("Loaded from {source}. The key is not shown.")).size(12).color(p.muted));
    } else {
        card = card.push(text("Load the current provider or enter one and save it.").size(12).color(p.muted));
    }
    card.into()
}

pub(super) fn view(app: &Hermes) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let dark = app.dark; let state = &app.connections; let mode = state.selected_mode;
    let input = |placeholder: &'static str, value: &str, on: fn(String) -> Action| text_input(placeholder, value).size(13).padding([7, 10]).width(280)
        .style(settings::field_style(dark)).on_input(move |v| Message::Connection(on(v)));
    let modes = container(row![
        segment("Local", mode == Mode::Local, Message::Connection(Action::Mode(Mode::Local)), p),
        segment("Remote", mode == Mode::Remote, Message::Connection(Action::Mode(Mode::Remote)), p),
        segment("Hermes Cloud", mode == Mode::Cloud, Message::Connection(Action::Mode(Mode::Cloud)), p),
        segment("SSH", mode == Mode::Ssh, Message::Connection(Action::Mode(Mode::Ssh)), p),
    ].spacing(2)).padding(2).style(move |_| ui::panel(p.ink(0.03), 4.0, Some(p.ink(0.06))));
    let description = match mode {
        Mode::Local => "Start a private Hermes backend on localhost. This is the default and works offline.",
        Mode::Remote => "Connect this desktop shell to a remote Hermes backend.",
        Mode::Cloud => "Sign in once to Hermes Cloud and pick from the agents on your account — no URL to paste.",
        Mode::Ssh => "Reach a Hermes install on another machine over SSH.",
    };
    let mut body = column![settings::section_title("Connection mode", dark), modes, text(description).size(13).color(p.muted)].spacing(10);
    if mode != Mode::Remote && !state.handoff_uri.is_empty() {
        body = body.push(text("Browser sign-in is waiting. Open Remote to approve it.").size(12).color(p.muted));
    }
    match mode {
        Mode::Local => { body = body.push(Space::new().height(8)).push(super::local_gateway::view(app)); }
        Mode::Remote => {
            let token_hint = if state.has_token { "saved · paste to replace" } else { "Paste session token" };
            body = body.push(Space::new().height(8)).push(settings::card(vec![
                settings::card_row("Remote URL", "Base URL for the remote dashboard backend. Path prefixes are supported, for example /hermes.",
                    input("https://hermes.example.com", &state.draft_url, Action::Url).into(), dark),
                settings::card_row("Session token", "The dashboard session token used for REST and WebSocket access. Leave blank to keep the saved token.",
                    text_input(token_hint, &state.token).secure(true).size(13).padding([7, 10]).width(280).style(settings::field_style(dark))
                        .on_input(|v| Message::Connection(Action::Token(v))).into(), dark),
                settings::card_row("CA certificate", "Optional PEM file for a gateway signed by a private certificate authority.",
                    input("Path to CA certificate", &state.draft_tls_ca, Action::TlsCa).into(), dark),
            ], dark));
            let url = state.draft_url.trim().to_owned();
            let status = app.library.as_ref().map(|l| gateway_oauth::status(l.root(), &url)).unwrap_or_default();
            let signed = status == Status::SignedIn;
            let mut oauth = row![text(if signed { "Signed in with the gateway's browser sign-in." } else { "Hosted gateways sign in with your browser; self-hosted ones may use a session token." }).size(12).color(p.muted).width(Fill)].spacing(8).align_y(Alignment::Center);
            if signed { oauth = oauth.push(button(text("Sign out").size(12)).padding([5, 10]).style(ui::quiet_button).on_press(Message::Connection(Action::GatewaySignOut))); }
            oauth = oauth.push(button(text(if state.signing_in { "Waiting for browser…" } else if signed { "Sign in again" } else { "Sign in with browser" }).size(12)).padding([5, 12])
                .on_press_maybe((!state.signing_in && !url.is_empty() && status != Status::ResetAvailable)
                    .then(|| Message::Connection(Action::GatewaySignIn(url.clone())))));
            body = body.push(Space::new().height(6)).push(oauth);
            if state.pending_enrollment.as_ref().is_some_and(|(base, _)| base.trim().trim_end_matches('/')==url.trim().trim_end_matches('/')) {
                body=body.push(button(text("Copy enrollment code").size(12)).padding([5,10]).style(ui::quiet_button).on_press(Message::Connection(Action::CopyEnrollmentCode)));
            }
            body = body.push(text_input("Paste Mercury browser sign-in link", &state.handoff_uri).size(12).padding([7, 10]).on_input(|v| Message::Connection(Action::HandoffUri(v))));
            if !state.handoff_uri.is_empty() {
                match parse_handoff(&state.handoff_uri) {
                    Ok(handoff) => {
                        body = body.push(text(format!("Compare this code with the browser: {}", &handoff.request[..8])).size(12).color(p.muted));
                        if !handoff.is_for(&url) {
                            body = body.push(text(format!("This link approves a browser sign-in to {}. Set that as the Remote URL to connect here.", handoff.gateway)).size(12).color(p.muted));
                        }
                        body = body.push(button(text("Codes match — approve browser sign-in").size(12)).padding([5, 12]).on_press(Message::Connection(Action::HandoffApprove)));
                    }
                    Err(error) => body = body.push(text(error).size(12).color(p.muted)),
                }
            }

            if status == Status::ResetAvailable {
                let ask = |label, action| button(text(label).size(12)).padding([5, 10]).style(ui::quiet_button)
                    .on_press_maybe((!state.signing_in).then_some(Message::Connection(action)));
                let (about, controls) = if state.confirm_reset {
                    ("This deletes the sign-ins of every gateway in this profile and cannot be undone. Reset them?",
                        row![ask("Cancel", Action::AskResetGatewaySignIns(false)), ask("Reset all gateway sign-ins", Action::ResetUnreadableGatewaySignIns)].spacing(8))
                } else {
                    ("Hermes could not open them. If your system's keychain is locked or Hermes was refused access, unlock it and restart Hermes. Reset them only if the key is lost.",
                        row![ask("Reset…", Action::AskResetGatewaySignIns(true))])
                };
                body = body.push(settings::card(vec![settings::card_row("Saved browser sign-ins are unreadable", about, controls.into(), dark)], dark));
            }
            body = body.push(Space::new().height(12)).push(provider_card(state, dark));
        }
        Mode::Cloud => {
            let signed_in = app.portal_connected;
            body = body.push(Space::new().height(8)).push(settings::card(vec![settings::card_row(
                if signed_in { "Signed in to Hermes Cloud" } else { "Hermes Cloud" },
                if signed_in { "Your Nous account is signed in. Cloud agents on this account appear here once Hermes Cloud is enabled for it." }
                    else { "Sign in to Hermes Cloud to discover the agents on your account." },
                button(text(if signed_in { "Account" } else { "Sign in to Hermes Cloud" }).size(13)).padding([7, 12])
                    .on_press(Message::SettingsView(settings::View::Accounts)).into(), dark)], dark));
            if signed_in { body = body.push(Space::new().height(12)).push(cloud_agents(state, dark)); }
            body = body.push(Space::new().height(12)).push(settings::card(vec![settings::card_row(
                "Remote provider", "Provider changes require the deployment token. Browser sign-ins are read-only.",
                text("Read-only").size(12).color(p.muted).into(), dark)], dark));
        }
        Mode::Ssh => {
            let mut hosts: Vec<String> = state.aliases.clone(); hosts.push("Custom (enter manually)…".into());
            let selected = state.aliases.iter().find(|a| **a == state.draft_ssh.host).cloned();
            let host_control: Element<'_, Message> = if state.aliases.is_empty() || (selected.is_none() && !state.draft_ssh.host.is_empty()) {
                input("user@host or alias", &state.draft_ssh.host, Action::Host).into()
            } else {
                pick_list(hosts, selected, |h| Message::Connection(Action::Host(h))).placeholder("Select a host…").text_size(13).padding([7, 10]).width(280).into()
            };
            body = body.push(Space::new().height(8)).push(settings::card(vec![
                settings::card_row("Host", "A Host alias from ~/.ssh/config, or Custom to type one.", host_control, dark),
                settings::card_row("User", "Blank = ~/.ssh/config or your current user.", input("from ~/.ssh/config", &state.draft_ssh.user, Action::User).into(), dark),
                settings::card_row("Port", "Blank = 22 or the ~/.ssh/config port.", input("22", &state.draft_ssh.port, Action::Port).into(), dark),
                settings::card_row("Identity file", "Private key path. Blank = ssh-agent or ~/.ssh/config.", input("~/.ssh/id_ed25519", &state.draft_ssh.key, Action::Key).into(), dark),
                settings::card_row("Hermes path (optional)", "Full path to the remote hermes binary. Blank = auto-detect.", input("auto-detect", &state.draft_ssh.hermes_path, Action::HermesPath).into(), dark),
                settings::card_row("Remote profile (optional)", "Run a named Hermes profile on that machine. Blank uses its default profile.", input("default", &state.draft_ssh.profile, Action::RemoteProfile).into(), dark),
            ], dark)).push(text("The first presented host key is trusted and pinned; later changes fail closed.").size(12).color(p.muted));
            body = body.push(Space::new().height(12)).push(provider_card(state, dark));
        }
    }
    if let Some(result) = &state.result {
        body = body.push(text(match result { Ok(s) | Err(s) => s.as_str() }).size(13).color(if result.is_ok() { p.accent } else { Color::from_rgb8(232, 98, 98) }));
    }
    if mode != Mode::Cloud && mode != Mode::Local {
        let test: Option<(&str, Action)> = match mode { Mode::Remote => Some(("Test remote", Action::TestRemote)), Mode::Ssh => Some(("Test SSH", Action::TestSsh)), _ => None };
        let mut actions = row![].spacing(12).align_y(Alignment::Center);
        if let Some((label, action)) = test {
            actions = actions.push(button(text(if state.testing { "Testing…" } else { label }).size(13)).padding([7, 12]).style(ui::quiet_button)
                .on_press_maybe((!state.testing).then_some(Message::Connection(action))));
        }
        if mode == Mode::Ssh {
            actions = actions.push(if state.tunnel.is_some() {
                button(text("Disconnect").size(13)).padding([7, 14]).style(ui::quiet_button).on_press(Message::Connection(Action::DisconnectSsh))
            } else {
                button(text(if state.connecting { "Connecting…" } else { "Connect" }).size(13)).padding([7, 14])
                    .on_press_maybe((!state.connecting && !state.draft_ssh.host.trim().is_empty()).then_some(Message::Connection(Action::ConnectSsh)))
            });
        }
        actions = actions.push(Space::new().width(Fill)).push(button(text("Save for next restart").size(13)).padding([7, 14])
            .on_press_maybe(state.dirty.then_some(Message::Connection(Action::Save))));
        body = body.push(actions);
        body = body.push(text(match mode {
            Mode::Remote => "Once saved with a URL and session token, new messages run on this gateway and their replies are kept in your local chat.",
            _ => "Connect starts Hermes on that machine over SSH and tunnels to it; while connected, new messages run there and their replies are kept in your local chat.",
        }).size(12).color(p.muted));
    }
    // Saved connections (connections-registry.tsx).
    let mut saved_rows: Vec<Element<'_, Message>> = state.config.saved.iter().enumerate().map(|(i, s)| {
        let connected = s.mode == Mode::Remote && app.gateway_pool.iter().any(|(route, conn)| matches!(route, super::remote::Route::Remote { origin, .. } if origin == s.url.trim().trim_end_matches('/')) && conn.is_open());
        let detail = match s.mode { Mode::Remote => format!("{} · {}", s.url, if connected { "Connected" } else { "Disconnected" }), Mode::Ssh => s.ssh.host.clone(), Mode::Cloud => "Hermes Cloud".into(), Mode::Local => "This computer".into() };
        settings::card_row_owned(s.name.clone(), detail,
            row![button(text(if connected { "Disconnect" } else { "Connect" }).size(12)).padding([5, 10]).on_press_maybe((s.mode == Mode::Remote).then(|| Message::Connection(if connected { Action::DisconnectSaved(i) } else { Action::ConnectSaved(i) }))),
                button(text("Use").size(12)).padding([5, 10]).on_press(Message::Connection(Action::UseSaved(i))),
                button(text("Remove").size(12)).padding([5, 10]).style(ui::quiet_button).on_press(Message::Connection(Action::RemoveSaved(i)))].spacing(6).into(), dark)
    }).collect();
    saved_rows.push(container(row![
        text_input("Name this connection", &state.name).size(13).padding([7, 10]).width(Length::Fill).style(settings::field_style(dark)).on_input(|v| Message::Connection(Action::SaveAs(v))),
        button(text("Save connection").size(13)).padding([7, 12]).on_press(Message::Connection(Action::SaveNamed)),
    ].spacing(8).align_y(Alignment::Center)).padding([12, 16]).into());
    body = body.push(Space::new().height(16)).push(settings::section_title("Saved connections", dark)).push(settings::card(saved_rows, dark));
    body = body.push(Space::new().height(16)).push(settings::section_title("Diagnostics", dark)).push(settings::card(vec![settings::card_row(
        "Open logs", "Reveal the desktop data folder in your file manager — useful when the gateway fails to start.",
        button(text("Open logs").size(13)).padding([7, 12]).on_press(Message::Connection(Action::OpenLogs)).into(), dark)], dark));
    settings::settings_content(body.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selecting_an_agent_keeps_the_one_the_host_serves() {
        let directory = tempfile::tempdir().unwrap();
        let mut state = State::load(directory.path());
        state.stock_profiles = vec![super::super::remote::StockProfile { name: "worker".into(), model: None }];

        state.select_agent("worker");
        assert_eq!(state.stock_profile(), "worker", "a served agent becomes the selection");
        state.select_agent("absent");
        assert_eq!(state.stock_profile(), "worker", "an agent the host does not serve is not selected");
    }

    #[test]
    fn changing_the_mode_address_or_credential_resets_stock_profile_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut state = State::load(root);
        let configured = Config { mode: Mode::Remote, url: "https://first.example".into(), ..state.config.clone() };
        let profile = super::super::remote::StockProfile { name: "worker".into(), model: None };
        state.install_config(root, configured.clone()).unwrap();
        for config in [
            Config { mode: Mode::Cloud, ..configured.clone() },
            Config { url: "https://second.example".into(), ..configured.clone() },
        ] {
            state.install_config(root, configured.clone()).unwrap();
            state.stock_profiles.push(profile.clone());
            state.stock_profile = Some(profile.name.clone());
            state.install_config(root, configured.clone()).unwrap();
            assert_eq!(state.stock_profile(), "worker");
            state.install_config(root, config).unwrap();
            assert!(state.stock_profiles.is_empty());
            assert_eq!(state.stock_profile(), "default");
        }
        state.install_config(root, configured.clone()).unwrap();
        state.stock_profiles.push(profile);
        state.stock_profile = Some("worker".into());
        state.selected_mode = configured.mode;
        state.draft_url = configured.url;
        state.token = "fixture-token".into();
        state.save_selected(root).unwrap();
        assert!(state.stock_profiles.is_empty());
        assert_eq!(state.stock_profile(), "default");
        assert!(!super::super::remote::Route::selected(root, &state).unwrap().is_stock());
    }
    #[test]
    fn pasted_credentials_are_bound_to_their_gateway() {
        let dir = tempfile::tempdir().unwrap();
        save_token(dir.path(), "https://a.example", "first").unwrap();
        save_token(dir.path(), "https://b.example", "second").unwrap();
        assert_eq!(saved_token(dir.path(), "https://a.example/").unwrap(), "first");
        assert_eq!(saved_token(dir.path(), "https://b.example").unwrap(), "second");
        let first = super::super::remote::Route::remote(dir.path(), "https://a.example", "").unwrap().view_key().unwrap();
        save_token(dir.path(), "https://a.example", "other-member").unwrap();
        let second = super::super::remote::Route::remote(dir.path(), "https://a.example", "").unwrap().view_key().unwrap();
        assert_ne!(first, second);
        delete_token(dir.path(), "https://a.example").unwrap();
        assert_eq!(saved_token(dir.path(), "https://b.example").unwrap(), "second");
    }
    #[test]
    fn handoff_links_are_read_in_the_shapes_browsers_and_chat_clients_produce() {
        let link = "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com%2Fmercury&request=abcdefgh123";
        for uri in [
            link,
            " \nmercury://gateway-sign-in/?gateway=https%3A%2F%2Fexample.com%2Fmercury&request=abcdefgh123\n",
            "mercury://gateway-sign-in?request=abcdefgh123&gateway=https://example.com/mercury/#",
        ] {
            let handoff = parse_handoff(uri).unwrap();
            assert_eq!(handoff.gateway, "https://example.com/mercury", "{uri}");
            assert_eq!(handoff.request, "abcdefgh123");
        }
        let handoff = parse_handoff(link).unwrap();
        assert!(handoff.is_for(" https://example.com/mercury/ "));
        assert!(!handoff.is_for("https://example.com"));
        for address in ["http://localhost:3000", "http://127.0.0.1:3000", "http://[::1]:3000"] {
            let uri = format!("mercury://gateway-sign-in?gateway={address}&request=ab-cd_12");
            let handoff = parse_handoff(&uri).unwrap();
            assert_eq!(handoff.gateway, address);
            assert_eq!(handoff.request, "ab-cd_12");
        }
        for uri in [
            "https://example.com/mercury/login",
            "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com&request=abc",
            "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com&request=abcdefgh&request=other",
            "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com&request=abcdefgh123&extra=1",
            "mercury://gateway-sign-in?gateway=http%3A%2F%2Fexample.com&request=abcdefgh123",
            "https://gateway-sign-in?gateway=https://example.com&request=abcdefgh123",
            "mercury://launch?gateway=https://example.com&request=abcdefgh123",
            "mercury://gateway-sign-in/pending?gateway=https://example.com&request=abcdefgh123",
            "mercury://gateway-sign-in?gateway=https://example.com&request=abcdefgh123#bookmark",
            "mercury://gateway-sign-in?gateway=https://example.com&request=abcd%2Bxyz",
        ] {
            assert!(parse_handoff(uri).is_err(), "{uri}");
        }
    }
    #[test]
    fn handoff_panel_shows_the_code_and_the_gateway_for_a_pasted_link() {
        use crate::interaction_tests::{element_texts, isolated_ui_test};

        isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let waiting = "Browser sign-in is waiting. Open Remote to approve it.";
            let code = "Compare this code with the browser: abcdefgh";
            let other_gateway = "This link approves a browser sign-in to https://example.com/mercury.";
            let shows = |app: &Hermes, text: &str| element_texts(view(app)).iter().any(|line| line.starts_with(text));

            app.connections.selected_mode = Mode::Local;
            assert!(!shows(&app, waiting));
            app.connections.handoff_uri = "mercury://gateway-sign-in?gateway=https://example.com/mercury&request=abcdefgh123".into();
            assert!(shows(&app, waiting));

            app.connections.selected_mode = Mode::Remote;
            app.connections.draft_url = "https://example.com".into();
            assert!(!shows(&app, waiting));
            assert!(shows(&app, code));
            assert!(shows(&app, other_gateway));
            app.connections.draft_url = "https://example.com/mercury/".into();
            assert!(shows(&app, code));
            assert!(!shows(&app, other_gateway));

            app.connections.handoff_uri.clear();
            assert!(!shows(&app, code));
            assert!(!shows(&app, NOT_A_SIGN_IN_LINK));
        });
    }

    #[test]
    fn named_ssh_save_refuses_an_invalid_profile_without_replacing_the_saved_row() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            app.connections.selected_mode = Mode::Ssh;
            app.connections.name = "Office".into();
            app.connections.draft_ssh.profile = "work-2".into();
            let _ = update(&mut app, Action::SaveNamed);
            assert_eq!(State::load(&root).config.saved[0].ssh.profile, "work-2");
            app.connections.name = "Office".into();
            app.connections.draft_ssh.profile = "team.eu".into();
            let _ = update(&mut app, Action::SaveNamed);
            assert!(app.connections.result.as_ref().unwrap().as_ref().unwrap_err().contains("not a profile name"));
            assert_eq!(app.connections.config.saved[0].ssh.profile, "work-2");
            assert_eq!(State::load(&root).config.saved[0].ssh.profile, "work-2");
            app.connections.selected_mode = Mode::Remote;
            app.connections.draft_url = "https://work.example".into();
            let _ = update(&mut app, Action::SaveNamed);
            assert_eq!(State::load(&root).config.saved[0].mode, Mode::Remote);
            app.connections.selected_mode = Mode::Ssh;
            app.connections.name = "Office".into();
            app.connections.draft_ssh.profile.clear();
            let _ = update(&mut app, Action::SaveNamed);
            assert_eq!(State::load(&root).config.saved[0].ssh.profile, "");
        });
    }

    #[test]
    fn a_remote_profile_is_validated_before_saving() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut state = State::default();
        state.selected_mode = Mode::Ssh;
        state.draft_ssh = Ssh { host: "box".into(), profile: "work/other".into(), ..Default::default() };
        let error = state.save_selected(root).unwrap_err();
        assert!(error.contains("not a profile name"), "{error}");
        state.draft_ssh.profile = "work-2".into();
        state.save_selected(root).unwrap();
        state.draft_ssh.profile = String::new();
        state.save_selected(root).unwrap();
        // A profile is an SSH detail: a remote row keeps one in its draft and
        // still saves, which is what the check must not reject.
        state.selected_mode = Mode::Remote;
        state.draft_url = "https://work.example".into();
        state.draft_ssh.profile = "not/a/profile".into();
        state.save_selected(root).unwrap();
    }

    #[test]
    fn config_round_trips_and_token_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::load(dir.path());
        assert_eq!(state.config.mode, Mode::Local);
        state.selected_mode = Mode::Ssh;
        state.draft_ssh.host = "box".into();
        state.draft_url = "https://test.example".into();
        state.token = "secret".into();
        state.save_selected(dir.path()).unwrap();
        let reopened = State::load(dir.path());
        assert_eq!(reopened.config.mode, Mode::Ssh);
        assert_eq!(reopened.config.ssh.host, "box");
        assert!(reopened.has_token);
        assert!(!std::fs::read_to_string(dir.path().join("connection.json")).unwrap().contains("secret"), "the token is not in the config file");
    }
    #[test]
    fn startup_waits_for_a_concurrent_session_token_delete() {
        use std::{sync::mpsc, time::Duration};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connection-token");
        std::fs::write(&path, "legacy-token").unwrap();
        let guard = credential_files::lock(&path).unwrap();

        let (started, starting) = mpsc::channel();
        let (finished, loaded) = mpsc::channel();
        let root = dir.path().to_owned();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            let _ = finished.send(State::load(&root).has_token);
        });
        starting.recv().unwrap();
        assert_eq!(loaded.recv_timeout(Duration::from_millis(75)), Err(mpsc::RecvTimeoutError::Timeout));
        credential_files::remove(&path).unwrap();
        drop(guard);

        assert!(!loaded.recv_timeout(Duration::from_secs(2)).unwrap());
        thread.join().unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn ssh_rejects_option_injection() {
        assert!(test_ssh(Ssh { host: "-oProxyCommand=x".into(), ..Default::default() }).is_err());
        assert!(test_ssh(Ssh::default()).is_err());
    }

    #[test]
    fn browsing_modes_preserves_live_route_and_local_persists() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::load(dir.path());
        assert_eq!(state.config.mode, Mode::Local);
        assert_eq!(state.selected_mode, Mode::Local);

        // Browsing Remote, Cloud, and SSH updates only the viewed tab, not the live route.
        for tab in [Mode::Remote, Mode::Cloud, Mode::Ssh] {
            state.select_mode(dir.path(), tab);
            assert_eq!(state.selected_mode, tab);
            assert_eq!(state.config.mode, Mode::Local);
            assert!(matches!(super::super::remote::Route::selected(dir.path(), &state), Ok(super::super::remote::Route::Local)));
        }

        // Saving Remote with an empty URL fails without mutating the live Local route.
        state.select_mode(dir.path(), Mode::Remote);
        assert!(state.save_selected(dir.path()).is_err());
        assert_eq!(state.config.mode, Mode::Local);

        // Saving Remote with a URL commits and persists it.
        state.draft_url = "https://hermes.example.com".into();
        state.token = "test-token".into();
        assert!(state.save_selected(dir.path()).is_ok());
        assert_eq!(state.config.mode, Mode::Remote);
        assert_eq!(State::load(dir.path()).config.mode, Mode::Remote);

        state.draft_url = "https://another.example.com".into();
        assert!(matches!(
            super::super::remote::Route::selected(dir.path(), &state),
            Ok(super::super::remote::Route::Remote { origin, .. }) if origin == "https://hermes.example.com"
        ));
        let attempt = state.start_attempt();

        // Switching back to Local immediately persists Local across restarts.
        state.select_mode(dir.path(), Mode::Local);
        assert_eq!(state.config.mode, Mode::Local);
        assert_eq!(state.selected_mode, Mode::Local);
        assert_ne!(state.route_attempt, Some(attempt));
        assert_eq!(State::load(dir.path()).config.mode, Mode::Local);
    }

    #[test]
    fn a_failed_save_preserves_the_active_gateway() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(path(dir.path())).unwrap();
        let mut state = State::load(dir.path());
        state.select_mode(dir.path(), Mode::Remote);
        state.draft_url = "https://hermes.example.com".into();
        assert!(state.save_selected(dir.path()).is_err());
        assert_eq!(state.config.mode, Mode::Local);
        assert!(state.config.url.is_empty());
    }

    #[test]
    fn a_go_provider_save_carries_the_native_route_and_key() {
        let form = ProviderForm {
            base_url: " https://opencode.ai/inference/go ".into(),
            model: " kimi-k3 ".into(),
            api_key: " go-fixture-key ".into(),
            kind: hermes_engine::ProviderKind::OpenCodeGo,
            protocol: Some("responses".into()),
            api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        };
        let body = provider_set_body(&form);
        assert_eq!(body["base_url"], "https://opencode.ai/inference/go");
        assert_eq!(body["model"], "kimi-k3");
        assert_eq!(body["kind"], "opencode_go");
        assert_eq!(body["protocol"], "responses");
        assert_eq!(body["api_base_url"], "https://opencode.ai/inference/go/openai/v1");
        assert_eq!(body["reasoning_field"], "reasoning_content");
        assert_eq!(body["reasoning_efforts"], serde_json::json!(["low", "high"]));
        assert_eq!(body["api_key"], "go-fixture-key");

        let plain = ProviderForm { reasoning_efforts: vec![], api_key: String::new(), ..form };
        let body = provider_set_body(&plain);
        assert!(body.get("reasoning_efforts").is_none());
        assert!(body.get("api_key").is_none());
    }

    #[test]
    fn provider_status_loads_the_go_route_fields() {
        let mut form = ProviderForm::default();
        provider_status(&mut form, &serde_json::json!({
            "base_url": "https://opencode.ai/inference/go",
            "model": "kimi-k3",
            "kind": "opencode_go",
            "protocol": "responses",
            "api_base_url": "https://opencode.ai/inference/go/openai/v1",
            "reasoning_field": "reasoning_content",
            "reasoning_efforts": ["low", "high", 7],
            "has_key": true,
            "source": "profile"
        }), "Provider saved.");
        assert_eq!(form.base_url, "https://opencode.ai/inference/go");
        assert_eq!(form.model, "kimi-k3");
        assert_eq!(form.kind, hermes_engine::ProviderKind::OpenCodeGo);
        assert_eq!(form.protocol.as_deref(), Some("responses"));
        assert_eq!(form.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(form.reasoning_field.as_deref(), Some("reasoning_content"));
        assert_eq!(form.reasoning_efforts, ["low", "high"]);
        assert!(form.has_key);
        assert_eq!(form.source, "profile");
        assert_eq!(form.result, Some(Ok("Provider saved.".into())));
    }

    #[test]
    fn a_commandcode_save_carries_the_route_and_zdr() {
        let form = ProviderForm {
            base_url: "https://api.commandcode.ai/provider/v1".into(),
            model: "claude-sonnet-5-5".into(),
            api_key: "cc-fixture-key".into(),
            kind: hermes_engine::ProviderKind::CommandCode,
            protocol: Some("messages".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            zdr: false,
            ..Default::default()
        };
        let body = provider_set_body(&form);
        assert_eq!(body["kind"], "commandcode");
        assert_eq!(body["protocol"], "messages");
        assert_eq!(body["reasoning_efforts"], serde_json::json!(["low", "high"]));
        assert_eq!(body["zdr"], false);
        assert_eq!(body["api_key"], "cc-fixture-key");
    }

    #[test]
    fn provider_status_defaults_commandcode_zdr_on_and_reads_the_reported_value() {
        let mut form = ProviderForm::default();
        assert!(form.zdr, "a new form starts ZDR-enabled");
        provider_status(&mut form, &serde_json::json!({
            "base_url": "https://api.commandcode.ai/provider/v1",
            "model": "claude-sonnet-5-5",
            "kind": "commandcode",
            "protocol": "messages",
            "zdr": false,
            "has_key": true,
            "source": "profile"
        }), "ok");
        assert!(!form.zdr);
    }
}

/// Settings › Gateways › Hermes Cloud: "Your agents".
fn cloud_agents(state: &State, dark: bool) -> Element<'_, Message> {
    use hermes_engine::portal::CloudDiscovery;
    let p = super::ui::palette(dark);
    let mut header = row![text("Your agents").size(13).font(super::ui::medium()), Space::new().width(Fill)].spacing(6).align_y(iced::Alignment::Center);
    if state.cloud_org.is_some() { header = header.push(button(text("Change org").size(12)).padding([3, 8]).style(super::ui::quiet_button).on_press(Message::Connection(Action::CloudDiscover(None)))); }
    header = header.push(button(text(if state.cloud_loading { "Loading…" } else { "Refresh" }).size(12)).padding([3, 8]).style(super::ui::quiet_button)
        .on_press_maybe((!state.cloud_loading).then(|| Message::Connection(Action::CloudDiscover(state.cloud_org.clone())))));
    let mut col = column![header].spacing(8);
    match &state.cloud {
        _ if state.cloud_loading => col = col.push(text("Loading your agents…").size(12).color(p.muted)),
        None => {}
        Some(Err(e)) => col = col.push(text(e.clone()).size(12).color(p.muted)),
        Some(Ok(CloudDiscovery::PickOrg(orgs))) => {
            col = col.push(text("Choose an organization").size(12).color(p.muted));
            let rows = orgs.iter().map(|o| settings::card_row_owned(o.name.clone(), format!("Role: {}", o.role),
                button(text("Select").size(12)).padding([5, 12]).on_press(Message::Connection(Action::CloudDiscover(Some(o.slug.clone().unwrap_or(o.id.clone()))))).into(), dark)).collect();
            col = col.push(settings::card(rows, dark));
        }
        Some(Ok(CloudDiscovery::Agents { agents, .. })) if agents.is_empty() => {
            col = col.push(row![text("No agents found on this account. Create one in the ").size(12).color(p.muted),
                button(text("Nous portal").size(12)).padding(0).style(super::ui::quiet_button).on_press(Message::Link("https://portal.nousresearch.com/agents".into())),
                text(", then refresh.").size(12).color(p.muted)].align_y(iced::Alignment::Center));
        }
        Some(Ok(CloudDiscovery::Agents { agents, .. })) => {
            let rows = agents.iter().map(|a| {
                let active = a.dashboard_url.as_deref().is_some_and(|u| u.trim_end_matches('/') == state.config.url.trim().trim_end_matches('/') && state.config.mode == Mode::Remote);
                let action: Element<'_, Message> = if active { text("Active in this window").size(12).color(p.accent).into() } else {
                    button(text(if a.dashboard_url.is_some() { "Connect" } else { "Provisioning…" }).size(12)).padding([5, 12])
                        .on_press_maybe(a.dashboard_url.clone().map(|u| Message::Connection(Action::CloudConnect(u)))).into()
                };
                let known = !a.gateway_state.trim().is_empty() && !a.gateway_state.eq_ignore_ascii_case("unknown");
                settings::card_row_owned(a.name.clone(), if known { format!("Status: {}", a.gateway_state) } else { String::new() }, action, dark)
            }).collect();
            col = col.push(settings::card(rows, dark));
        }
    }
    col.into()
}

#[cfg(all(test, unix))]
mod probe_tests {
    #[test]
    fn the_probe_runs_a_hermes_path_with_spaces_and_runs_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("My Tools");
        std::fs::create_dir(&folder).unwrap();
        let hermes = folder.join("hermes; touch pwned");
        std::fs::write(&hermes, "#!/bin/sh\necho 'Hermes Agent v9'\n").unwrap();
        std::fs::set_permissions(&hermes, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new("sh").current_dir(dir.path())
            .arg("-c").arg(super::probe_script(hermes.to_str().unwrap())).output().unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("Hermes Agent v9"), "{output:?}");
        assert!(!dir.path().join("pwned").exists());
    }
}
