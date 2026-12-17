use crate::i18n::tr;
use super::*;
use serde_json::{Value, json};

pub(super) mod approval_mode;
pub(super) mod listing;
pub(super) mod machines;
#[cfg(test)]
mod plugin_command_tests;
#[cfg(test)]
#[path = "chat_view/quick_entry_tests.rs"]
mod quick_entry_tests;
#[cfg(test)]
mod stock_transcript_tests;

/// `(audience_available, project_scope_available)` from a session-list reply. Project scopes are a
/// feature of the audience surface, so they stay off when it is off: a gateway that reports the one
/// without the other never gets project-scoped listings.
fn scope_flags(rows: &Value) -> (bool, bool) {
    let audience = rows["audience_available"].as_bool() == Some(true);
    (audience, rows["project_scope_available"].as_bool() == Some(true) && audience)
}

/// A draft belongs to a session that has nothing in it yet, and only to a local one: a remote chat
/// exists on the backend the moment it is created, so opening it is never a draft.
fn draft_after_open(empty: bool, remote: bool) -> bool {
    empty && !remote
}

/// A draft survives a snapshot only while the session is still empty and nothing is running.
fn still_draft(was_draft: bool, empty: bool, running: bool) -> bool {
    was_draft && empty && !running
}

/// The row a stored page must not take away: the chat this window has open is not in a stored
/// listing (it is a resume inventory), so its own row, its position in the list and its folder are
/// carried across the replacement. `None` for no open chat and for a roster chat, which belongs to
/// its roster list instead.
fn keep_open_row(
    current: Option<&SessionSummary>,
    sessions: &[SessionSummary],
    workspaces: &std::collections::HashMap<String, String>,
) -> Option<(SessionSummary, usize, Option<String>)> {
    let current = current.filter(|current| current.roster_audience.is_none())?;
    let known = sessions.iter().find(|session| session.id == current.id);
    Some((
        known.cloned().unwrap_or_else(|| current.clone()),
        sessions.iter().position(|session| session.id == current.id).unwrap_or(0),
        workspaces.get(&current.id).cloned(),
    ))
}

/// A workspace group needs a path to name itself after.
fn has_workspace(path: &str) -> bool {
    !path.trim().is_empty()
}

#[derive(Default)]
pub(super) struct View {
    pub(super) connection: Option<Arc<remote::Connection>>,
    approval: approval_mode::State,
    pub(super) goal: approval_mode::goal::State,
    listing_revision: u64,
    sid: Option<String>,
    pub detach: Option<CancellationToken>,
    pub ready: bool,
    pub(super) pause: super::reply_pause::ReplyPause,
    draft_loaded: bool,
    pub remote_projects: Vec<(String, String)>,
    /// Session id -> the workspace folder the gateway reports for it (stock list `picker` fields).
    pub remote_workspaces: std::collections::HashMap<String, String>,
    pub scope: Option<String>,
    pub scopes_available: bool,
    pub roster_audience: Option<mercury_library::RosterAudience>,
    audience_available: bool,
    /// The turn the open chat is on. A terminal frame older than this one is stale.
    pub generation: u64,
    pub pending_queue: Vec<Queued>,
    pending: Option<PendingSubmission>,
    pub submitting: bool,
    pub settings_explicit: bool,
    pub(super) held: super::settings_hold::Held,
    /// The model the remote session runs, from its last snapshot; local settings do not apply to it.
    pub remote_model: Option<String>,
    pub remote_provider_kind: Option<mercury_engine::ProviderKind>,
    pub remote_options: mercury_engine::models::GenerationOptions,
    settings_revision: u64,
    creating: bool,
    create_params: Option<Value>,
    quick_prompt: Option<String>,
    terminal_status: Option<(u64, mercury_engine::Status)>,
    /// The reasoning a turn streamed, per `(turn, entry)`: the gateway's `reasoning.delta`
    /// frames are not part of the assistant text, so they ride beside it and render folded.
    pub thinking: std::collections::BTreeMap<(usize, usize), String>,
    pub tasks: Vec<Task<Message>>,
    pending_plugin: Option<PendingPluginCommand>,
}
struct PendingPluginCommand { connection: Arc<remote::Connection>, name:String, args:String, epoch:u64, session_id:Option<String>, request_id:Option<String> }
pub(super) struct Queued {
    pub id: String,
    pub status: String,
    pub text: String,
    pub generation: u64,
}
#[derive(Clone, Copy)]
pub(super) enum QueueAction {
    Resume,
    Cancel,
    MarkInterrupted(u64),
}
impl Drop for View {
    fn drop(&mut self) {
        if let Some(detach) = self.detach.take() {
            detach.cancel();
        }
    }
}
impl View {
    fn mark_unready(&mut self) {
        self.ready = false;
        self.approval = Default::default();
        self.goal.reset();
    }
    pub fn is_remote(&self) -> bool { matches!(self.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) }
    pub fn route_key(&self) -> Option<String> { self.connection.as_ref()?.route.view_key() }
    /// The key an unsolicited, route-scoped gateway event carries. Without a connection there is
    /// no gateway to hear from; the local profile's key names its own list.
    pub fn route_event_key(&self) -> String { self.connection.as_ref().map(|connection| connection.route.event_key()).unwrap_or_else(|| "local".into()) }
    pub(super) fn connection(&self) -> Option<Arc<remote::Connection>> { self.connection.clone() }
    /// The session this window has attached; a surface outside this module addresses it by id.
    pub(super) fn session_id(&self) -> Option<&str> { self.sid.as_deref() }
    pub(super) fn connected(&self) -> bool { self.connection.as_ref().is_some_and(|connection|connection.is_open()) }
    pub fn remote_not_ready(&self) -> bool {
        !self.ready && self.is_remote()
    }
}
impl View {
    pub fn backend_route(&self) -> Option<&remote::Route> {
        self.connection.as_ref().map(|conn| &conn.route)
    }
}
#[cfg(test)]
impl View {
    pub fn has_startup_provider(&self, provider: &Config) -> bool {
        self.connection.as_ref().is_some_and(|connection| connection.has_startup_provider(provider))
    }
}

/// Who sent a submission: it decides what acceptance is allowed to touch. A composer send
/// consumes the draft, a Quick Entry capture stays retryable when refused, and a transcript
/// resend owns neither the draft nor a capture.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Origin {
    Composer,
    QuickEntry,
    Transcript,
}

struct PendingSubmission {
    id: String,
    params: Value,
    origin: Origin,
}

impl Mercury {
    /// A Quick Entry retry sends its capture under the submission it was first sent with, even
    /// after opening the chat again cleared the pending one.
    pub(super) fn restore_capture_submission(&mut self, id: String, params: Value) {
        self.chat.pending = Some(PendingSubmission { id, params, origin: Origin::QuickEntry });
    }

    pub(super) fn disconnect_gateway(&mut self, route: &remote::Route) -> Result<(), String> {
        if self.chat.connection.as_ref().is_some_and(|connection| &connection.route == route) {
            self.save_draft()?;
            self.voice.stop_all();
            self.bots.clear_remote();
            self.chat = View::default(); self.run_id = self.run_id.wrapping_add(1);
            self.current = None; self.session = None; self.sessions.clear(); self.tabs = tabs::State::default();
            self.history = History::default(); self.composer = text_editor::Content::new();
            self.draft_files = attachments::DraftFiles::default(); self.approvals.clear(); self.subagents.clear();
            self.running = false; self.stopping = false; self.rebuild_markdown(); self.terminal.clear_context(); self.slash.invalidate();
        }
        self.machines.invalidate(route);
        if let Some(connection) = self.gateway_pool.remove(route) { connection.close(); }
        Ok(())
    }
    pub(super) fn discard_signed_out(&mut self, route: &remote::Route) {
        if self.chat.connection.as_ref().is_some_and(|connection| &connection.route == route) {
            let _ = self.gateway_update(remote::Update::SignedOut);
        }
    }
    pub(super) fn select_gateway_scope(&mut self, scope: Option<String>) -> Task<Message> {
        if (!self.chat.scopes_available && self.chat.roster_audience.is_none()) || (self.chat.scope == scope && self.chat.roster_audience.is_none()) { return Task::none(); }
        if scope.as_ref().is_some_and(|id| !self.chat.remote_projects.iter().any(|(known, _)| known == id)) { return Task::none(); }
        if self.running { self.note(tr("Wait for the current turn before changing scope.")); return Task::none(); }
        if let Err(error) = self.save_draft() { self.error(error); return Task::none(); }
        self.voice.stop_all();
        if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
        self.run_id = self.run_id.wrapping_add(1);
        self.bots.roster = false;
        self.chat.held = Default::default();
        self.chat.scope = scope; self.chat.roster_audience = None; self.chat.sid = None; self.chat.mark_unready(); self.chat.draft_loaded = false;
        self.chat.creating = false; self.chat.create_params = None; self.chat.pending = None; self.chat.pending_plugin = None;
        self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.pause=Default::default(); self.chat.quick_prompt=None;
        self.current = None; self.session = None; self.sessions.clear(); self.tabs = tabs::State::default(); self.fresh_draft = false;
        self.history = History::default(); self.composer = text_editor::Content::new();
        self.draft_files = attachments::DraftFiles::default(); self.approvals.clear(); self.rebuild_markdown(); self.terminal.clear_context();
        self.slash.invalidate();
        self.list_gateway_chats();
        self.screen = Screen::Chat;
        Task::none()
    }
    pub(super) fn gateway_policy(&mut self, route: remote::Route, withdrawn: bool) -> Task<Message> {
        if !self.gateway_pool.contains_key(&route) { return Task::none(); }
        let selected = self.chat.connection.as_ref().is_some_and(|connection| connection.route == route);
        if !selected { self.machines.invalidate(&route); }
        if withdrawn {
            if let (Some(library), remote::Route::Remote { origin, stock_base, binding, token, .. }) = (&self.library, &route) && token.is_empty() {
                if let Err(error) = gateway_oauth::forget_withdrawn(library.root(), stock_base.as_deref().unwrap_or(origin), binding) { self.error(error); }
            }
            if let Some(connection) = self.gateway_pool.remove(&route) { connection.close(); }
        }
        if selected {
            return self.gateway_update(if withdrawn { remote::Update::AccessWithdrawn } else { remote::Update::PolicyChanged });
        }
        if withdrawn && let (Some(library), Some(key)) = (&self.library, route.view_key()) {
            let path = remote::cache(&library.root().join("gateway-views"), &key);
            if let Err(error) = std::fs::remove_dir_all(path) && error.kind() != std::io::ErrorKind::NotFound {
                self.error(crate::tr_format!("Could not remove the revoked gateway cache: {error}", "无法删除已撤销访问权限的网关缓存：{error}", "無法刪除已撤銷存取權限的閘道快取：{error}"));
            }
        }
        Task::none()
    }
    pub(super) fn sync_selected_settings(&mut self, remote_changes: Option<serde_json::Map<String, Value>>) -> Task<Message> {
        self.chat.settings_explicit = true;
        let remote = self.chat.is_remote();
        if self.chat.submitting
            || (remote && remote_changes.as_ref().is_none_or(serde_json::Map::is_empty))
            || (!remote && self.connections.config.mode != connections::Mode::Local)
        {
            return Task::none();
        }
        let Some(sid) = self.chat.sid.clone() else { return Task::none(); };
        let conn = match self.chat_connection() {
            Ok(conn) => conn,
            Err(error) => { self.error(error); return Task::none(); }
        };
        self.chat.settings_revision = self.chat.settings_revision.wrapping_add(1);
        let revision = self.chat.settings_revision;
        if let Some(changes) = remote_changes.filter(|_| remote) {
            let epoch = self.run_id;
            self.note(tr("Applying chat settings…"));
            return Task::perform(async move { conn.configure_remote_options(&sid, &changes).await },
                move |result| Message::Gateway(epoch, remote::Update::Configured(revision, result)));
        }
        let selection = conn.select_settings();
        let provider = self.config.clone();
        let options = self.models.options.clone();
        let epoch = self.run_id;
        self.note(tr("Applying chat settings…"));
        Task::perform(async move { conn.configure_session(&sid, &provider, &options, selection).await },
            move |result| Message::Gateway(epoch, remote::Update::Configured(revision, result)))
    }
    pub fn restore_gateway_chat(&mut self, existing: Option<SessionSummary>) {
        let conn = match self.chat_connection() {
            Ok(c) => c,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        if let remote::Route::Remote { .. } = &conn.route {
            let view_key = conn.route.view_key().expect("remote view key");
            let Some(library) = &self.library else {
                return;
            };
            let root = library.root();
            let dir = remote::cache(&root.join("gateway-views"), &view_key);
            let selected = secondary_session().or_else(|| {
                self.appearance.preferences.reopen_last_chat
                    .then(|| std::fs::read_to_string(dir.join("last-general-session")).ok()).flatten()
            });
            self.tabs = tabs::State::default();
            self.sessions.clear();
            let scope = if secondary_session().is_some() { super::WindowScope::from_args(std::env::args()) } else { super::WindowScope::default() };
            if let Some(mut summary) = selected
                .and_then(|id| remote::remote_summary(root, &view_key, &json!({"id":id})))
            {
                summary.project_id = scope.project;
                summary.roster_audience = scope.roster;
                self.chat.scope = summary.project_id.clone();
                self.chat.roster_audience = summary.roster_audience.clone();
                self.open_gateway_chat(summary);
            } else {
                self.list_gateway_chats();
            }
        } else if let Some(summary) = existing {
            self.open_gateway_chat(summary);
        } else {
            self.create_chat();
        }
    }
    /// Re-open the current remote session so its model label reflects a
    /// provider change saved from Settings. The route itself is unchanged.
    /// Drop the current remote connection so the selected route is rebuilt
    /// with the newly accepted certificate pin.
    pub fn reset_gateway_connection(&mut self) {
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        self.chat.connection = None;
        self.chat.mark_unready();
    }
    pub fn refresh_gateway_chat(&mut self) -> Task<Message> {
        let (Some(conn), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.clone()) else {
            return Task::none();
        };
        if !matches!(conn.route, remote::Route::Remote { .. }) {
            return Task::none();
        }
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        self.run_id = self.run_id.wrapping_add(1);
        // Old-run picker and capture callbacks will now be discarded.
        self.advance_draft_epoch();
        self.chat.mark_unready();
        self.chat.held.applying = false;
        let detach = CancellationToken::new();
        self.chat.detach = Some(detach.clone());
        self.chat.tasks.push(conn.watch(sid, self.run_id, detach, self.stream_mode.subscribe()));
        Task::none()
    }
    pub fn refresh_gateway_route(&mut self) {
        self.route_to_chat(None);
    }

    fn route_to_chat(&mut self, requested: Option<SessionSummary>) {
        let Some(root) = self.library.as_ref().map(|l| l.root().to_owned()) else {
            return;
        };
        let route = remote::Route::selected(&root, &self.connections);
        if requested.is_none() && let Ok(route) = &route
            && self
                .chat
                .connection
                .as_ref()
                .is_some_and(|c| c.matches(&root, route))
        {
            return;
        }
        if requested.is_none() && let Err(e) = self.save_draft() {
            self.error(e);
            return;
        }
        if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
        self.machines = machines::List::default();
        self.bots.clear_remote();
        self.chat = View::default();
        self.slash.invalidate();
        self.run_id = self.run_id.wrapping_add(1);
        self.message_menu = None;
        self.composer_menu = false;
        self.voice.stop_all();
        self.current = None;
        self.session = None;
        self.sessions.clear(); self.tabs = tabs::State::default();
        self.composer = text_editor::Content::new(); self.draft_files = attachments::DraftFiles::default();
        self.approvals.clear();
        self.subagents.clear();
        self.running = false;
        self.history = History::default();
        self.rebuild_markdown();
        self.sync_terminal_context();
        if let Err(e) = route {
            self.error(e);
            return;
        }
        let prior = if self.connections.config.mode == connections::Mode::Local {
            self.restore_local_sidebar(requested.as_ref())
        } else {
            None
        };
        if let Some(summary) = requested {
            if self.connections.config.mode != connections::Mode::Local {
                self.chat.scope = summary.project_id.clone();
                self.chat.scopes_available = self.chat.scope.is_some();
            }
            self.open_gateway_chat(summary);
        } else {
            self.restore_gateway_chat(prior);
        }
        if self.bots.roster && self.chat.is_remote() {
            let task = super::bots::update_remote(self, super::bots::Action::RemoteRefresh);
            self.chat.tasks.push(task);
        }
    }
    pub fn quick_chat(&mut self, prompt: String, new: bool) -> Task<Message> {
        if new && self.chat.roster_audience.is_some() { self.note(tr("Return to General or a project to create a new chat.")); return Task::none(); }
        if new || self.current.is_none() {
            self.create_chat();
        }
        if self.chat.creating || !self.chat.ready {
            self.chat.quick_prompt = Some(prompt);
            return Task::none();
        }
        self.send_prompt(prompt, false)
    }
    pub(super) fn pooled_gateway(&mut self, root: PathBuf, route: remote::Route) -> Arc<remote::Connection> {
        if let remote::Route::Remote { origin, binding, tls_ca, tls_pin, .. } = &route {
            let stale: Vec<_> = self.gateway_pool.keys().filter(|key| {
                key.auth_origin() == route.auth_origin() && **key != route && matches!(
                    key, remote::Route::Remote { profile: None, origin: old, binding: old_binding, tls_ca: old_ca, tls_pin: old_pin, .. }
                        if old == origin || old_binding != binding || old_ca != tls_ca || old_pin != tls_pin
                )
            }).cloned().collect();
            for key in stale { if let Some(connection) = self.gateway_pool.remove(&key) { connection.close(); } }
        }
        if let Some(connection) = self.gateway_pool.get(&route) { return connection.clone(); }
        let connection = remote::Connection::new(root, route.clone(), self.config.clone());
        self.chat.tasks.push(connection.clone().watch_policy());
        self.chat.tasks.push(connection.clone().watch_catalog());
        self.gateway_pool.insert(route, connection.clone());
        connection
    }
    pub(super) fn chat_connection(&mut self) -> Result<Arc<remote::Connection>, String> {
        let root = self
            .library
            .as_ref()
            .ok_or(tr("Open a profile first"))?
            .root()
            .to_owned();
        let route = remote::Route::selected(&root, &self.connections)?;
        if let Some(conn) = &self.chat.connection
            && conn.matches(&root, &route)
        {
            return Ok(conn.clone());
        }
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        let conn = self.pooled_gateway(root, route);
        if self.chat.pending_plugin.as_ref().is_some_and(|pending|!Arc::ptr_eq(&pending.connection,&conn)){self.chat.pending_plugin=None;}
        self.chat.connection = Some(conn.clone());
        self.chat.mark_unready();
        self.chat.draft_loaded = false;
        Ok(conn)
    }

    pub(super) fn run_plugin_command(&mut self,name:String,args:String)->Task<Message>{
        let connection=match self.chat_connection(){Ok(conn)=>conn,Err(error)=>{self.error(error);return Task::none()}};
        let epoch=self.run_id;
        if let Some(session_id)=self.chat.sid.clone().filter(|_|self.chat.ready){
            return dispatch_plugin_command(connection,session_id,epoch,name,args,None);
        }
        let session_id=self.chat.sid.clone();
        self.chat.pending_plugin=Some(PendingPluginCommand{connection,name,args,epoch,session_id:session_id.clone(),request_id:None});
        if session_id.is_some(){Task::none()}else{self.update(Message::NewChat)}
    }

    pub(super) fn run_skill_command(&mut self, name:String, args:String, from_composer:bool)->Task<Message>{
        let connection=match self.chat_connection(){Ok(conn)=>conn,Err(error)=>{self.error(error);return Task::none()}};
        if connection.route != remote::Route::Local {
            self.error(tr("Skill drafts require a private local profile conversation."));
            return Task::none();
        }
        if self.chat.sid.is_none() && !self.chat.creating {
            self.create_chat();
            if self.chat.sid.is_none() && !self.chat.creating { return Task::none(); }
        }
        let epoch=self.run_id;
        let session_id=self.chat.sid.clone();
        let command=format!("/{name} {args}").trim_end().to_owned();
        let request_id=match self.slash.begin_skill_request(connection.clone(),session_id.clone(),command,from_composer){
            Ok(id)=>id,
            Err(error)=>{self.note(error);return Task::none()}
        };
        if let Some(session_id)=session_id.as_ref().filter(|_|self.chat.ready){
            return dispatch_plugin_command(connection,session_id.clone(),epoch,name,args,Some(request_id));
        }
        self.chat.pending_plugin=Some(PendingPluginCommand{connection,name,args,epoch,session_id:session_id.clone(),request_id:Some(request_id)});
        Task::none()
    }

    pub(super) fn plugin_target_is_current(&self,connection:&Arc<remote::Connection>,session_id:&str,epoch:u64)->bool{
        epoch==self.run_id && self.chat.sid.as_deref()==Some(session_id) && self.chat.ready
            && self.chat.connection.as_ref().is_some_and(|current|Arc::ptr_eq(current,connection))
    }

    fn dispatch_pending_plugin(&mut self,session_id:&str)->Task<Message>{
        let Some(pending)=self.chat.pending_plugin.take() else{return Task::none()};
        if pending.epoch!=self.run_id || pending.session_id.as_deref()!=Some(session_id)
            || self.chat.connection.as_ref().is_none_or(|conn|!Arc::ptr_eq(conn,&pending.connection)) { return Task::none(); }
        if let Some(request_id)=pending.request_id.as_deref(){self.slash.attach_skill_request(request_id,session_id);}
        dispatch_plugin_command(pending.connection,session_id.to_owned(),pending.epoch,pending.name,pending.args,pending.request_id)
    }
    pub fn find_chat(&self, id: &str) -> Option<SessionSummary> {
        if let Some(remote::Route::Remote { .. }) = self.chat.connection.as_ref().map(|conn| &conn.route) {
            return self.sessions.iter().find(|summary| summary.id == id).cloned().or_else(|| {
                let library = self.library.as_ref()?;
                let title = self.tabs.entries.iter().find(|tab| tab.id == id).map(|tab| tab.title.as_str()).unwrap_or("New chat");
                remote::remote_summary(library.root(), &self.chat.connection.as_ref()?.route.view_key()?, &json!({"id":id,"title":title,"project_id":self.chat.scope,"roster_audience":self.chat.roster_audience}))
            });
        }
        self.sessions
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .or_else(|| self.library.as_ref()?.session(id).ok())
    }
    pub fn open_gateway_chat(&mut self, summary: SessionSummary) {
        if self.draft_files.pending > 0 && self.current.as_ref().is_some_and(|current| current.id != summary.id) {
            self.note(tr("Wait for the attachment to finish before opening another chat."));
            return;
        }
        let conn = match self.chat_connection() {
            Ok(c) => c,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        if let Some(view_key) = conn.route.view_key() {
            let Some(library) = &self.library else { return };
            let expected = remote::remote_summary(library.root(), &view_key, &json!({"id":summary.id}));
            if expected.as_ref().is_none_or(|item| item.directory != summary.directory) {
                self.error(tr("That chat belongs to another gateway or sign-in."));
                return;
            }
            if summary.roster_audience != self.chat.roster_audience || (self.chat.scopes_available && summary.project_id != self.chat.scope) {
                self.error(tr("That chat belongs to another gateway scope."));
                return;
            }
        }
        if let Some(request_id) = self.chat.pending_plugin.take_if(|pending| {
            pending.session_id.as_deref() != Some(summary.id.as_str()) || !Arc::ptr_eq(&pending.connection, &conn)
        }).and_then(|pending| pending.request_id) {
            self.slash.fail_skill_request(&request_id);
        }
        if self.current.as_ref().is_some_and(|s| s.id == summary.id) && self.chat.ready {
            self.screen = Screen::Chat;
            return;
        }
        if let Err(e) = self.save_draft() {
            self.error(e);
            return;
        }
        if let Err(e) = std::fs::create_dir_all(&summary.directory) {
            self.error(crate::tr_format!("Could not open the draft folder: {e}", "无法打开草稿文件夹：{e}", "無法開啟草稿資料夾：{e}"));
            return;
        }
        let sid = match &conn.route {
            remote::Route::Local => summary.id.clone(),
            remote::Route::Remote { origin, .. } => {
                // Existing releases recorded their remote binding alongside a local transcript.
                let binding = std::fs::read(summary.directory.join("remote-session.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                binding
                    .as_ref()
                    .filter(|v| v["url"].as_str() == Some(origin))
                    .and_then(|v| v["session_id"].as_str())
                    .unwrap_or(&summary.id)
                    .to_owned()
            }
        };
        self.voice.stop_all();
        if let Some(detach) = self.chat.detach.take() {
            detach.cancel();
        }
        self.run_id = self.run_id.wrapping_add(1);
        if let Some(pending)=self.chat.pending_plugin.as_mut(){pending.epoch=self.run_id;}
        self.chat.mark_unready();
        self.chat.draft_loaded = false;
        self.chat.generation = 0;
        self.chat.held = Default::default();
        self.chat.terminal_status = None;
        self.chat.pause = Default::default();
        self.chat.submitting = false;
        self.chat.pending = None;
        self.chat.creating = false;
        self.chat.create_params = None;
        self.running = false;
        self.stopping = false;
        self.approvals.clear();
        self.subagents.clear();
        self.session = None;
        self.history = History::default();
        self.chat.thinking.clear();
        self.rebuild_markdown();
        self.session_menu = None;
        self.message_menu = None;
        self.composer_menu = false;
        self.rename = None;
        self.follow_stream = true;
        self.chat_scroll = None;
        self.chat_anchor = None;
        self.pending_scroll_restore = false;
        let remote = matches!(&conn.route, remote::Route::Remote { .. });
        let draft = if remote { String::new() } else { std::fs::read_to_string(summary.directory.join("draft.txt")).unwrap_or_default() };
        self.composer = text_editor::Content::with_text(&draft);
        self.draft_files = match if remote { Ok(attachments::DraftFiles::default()) } else { attachments::DraftFiles::load(&summary.directory) } {
            Ok(files) => files,
            Err(e) => {
                self.error(e);
                attachments::DraftFiles::default()
            }
        };
        if let Some(library) = &self.library {
            match &conn.route {
                remote::Route::Local => {
                    if let Err(e) = library.select_session(&summary.id) {
                        self.error(e.to_string());
                    }
                }
                remote::Route::Remote { .. } => {
                    let dir = remote::cache(&library.root().join("gateway-views"), &conn.route.view_key().expect("remote view key"));
                    if self.chat.scope.is_none() && self.chat.roster_audience.is_none() && let Err(e) = std::fs::write(dir.join("last-general-session"), &sid) {
                        self.error(e.to_string());
                    }
                }
            }
        }
        // The route decides this, not the connection: a remote chat exists on the host the moment
        // it is created, so opening one is never a draft (a hidden draft row reads as a bug).
        self.fresh_draft = draft_after_open(summary.is_empty_draft(), remote);
        self.refresh_archived_availability();
        self.tabs.activate(&summary, self.fresh_draft);
        if remote && !self.sessions.iter().any(|known| known.id == summary.id) {
            self.sessions.insert(0, summary.clone());
        }
        self.current = Some(summary);
        self.save_tabs();
        // An open Files pane follows the chat to its project instead of going blank.
        let files_open = self.right_pane == Some(RightPane::Files);
        let files = self.files.reset(if files_open { self.workspace() } else { None });
        if files_open { self.chat.tasks.push(files.map(Message::Files)); }
        let _ = self.git.reset(None);
        self.sync_terminal_context();
        self.screen = Screen::Chat;
        let detach = CancellationToken::new();
        self.chat.detach = Some(detach.clone());
        self.chat.sid = Some(sid.clone());
        self.chat.tasks.push(conn.watch(sid, self.run_id, detach, self.stream_mode.subscribe()));
        self.list_gateway_chats();
    }
    pub(super) fn open_remote_roster(&mut self, summary: SessionSummary) {
        if !self.chat.is_remote() || summary.roster_audience.is_none() { return; }
        if self.running || self.draft_files.pending > 0 { self.note(tr("Wait for the current work before switching chats.")); return; }
        if let Err(error) = self.save_draft() { self.error(error); return; }
        if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
        self.run_id = self.run_id.wrapping_add(1);
        self.chat.held = Default::default();
        self.chat.scope = None; self.chat.roster_audience = summary.roster_audience.clone();
        self.chat.sid = None; self.chat.mark_unready(); self.chat.draft_loaded = false;
        self.chat.creating = false; self.chat.create_params = None; self.chat.pending = None; self.chat.pending_plugin = None;
        self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.pause=Default::default(); self.chat.quick_prompt=None;
        self.current = None; self.session = None; self.tabs = tabs::State::default(); self.history = History::default();
        self.composer = text_editor::Content::new(); self.draft_files = attachments::DraftFiles::default();
        self.approvals.clear(); self.subagents.clear(); self.rebuild_markdown(); self.terminal.clear_context(); self.slash.invalidate();
        self.open_gateway_chat(summary);
    }
    pub(super) fn close_deleted_roster(&mut self) {
        let directory=self.current.as_ref().map(|current|current.directory.clone());
        if let Some(detach)=self.chat.detach.take(){detach.cancel();}
        self.run_id=self.run_id.wrapping_add(1); self.bots.roster=false;
        self.chat.held = Default::default();
        self.chat.roster_audience=None; self.chat.scope=None; self.chat.sid=None; self.chat.mark_unready(); self.chat.draft_loaded=false;
        self.chat.pending=None; self.chat.pending_plugin=None; self.chat.creating=false; self.chat.create_params=None;
        self.chat.pending_queue.clear();self.chat.submitting=false;self.chat.generation=0;self.chat.terminal_status=None; self.chat.pause=Default::default();self.chat.quick_prompt=None;self.fresh_draft=false;
        self.current=None;self.session=None;self.sessions.clear();self.tabs=tabs::State::default();self.history=History::default();
        self.composer=text_editor::Content::new();self.draft_files=attachments::DraftFiles::default();self.approvals.clear();self.subagents.clear();
        self.running=false;self.stopping=false;self.rebuild_markdown();self.terminal.clear_context();self.slash.invalidate();
        if let Some(directory)=directory && let Err(error)=std::fs::remove_dir_all(directory) && error.kind()!=std::io::ErrorKind::NotFound {self.error(crate::tr_format!("Could not remove the deleted chat cache: {error}", "无法清除已删除聊天的缓存：{error}", "無法清除已刪除聊天的快取：{error}"));}
        self.list_gateway_chats();
    }
    pub fn create_gateway_chat(&mut self) {
        if self.chat.roster_audience.is_some() { self.note(tr("Return to General or a project to create a new chat.")); return; }
        if self.chat.creating {
            return;
        }
        let conn = match self.chat_connection() {
            Ok(c) => c,
            Err(e) => {
                self.error(e);
                return;
            }
        };
        let mut params = json!({"source":"gui","title":"New chat"});
        if conn.route != remote::Route::Local && self.chat.scopes_available {
            if let Some(project_id) = &self.chat.scope { params["project_id"] = json!(project_id); }
        }
        if conn.route == remote::Route::Local {
            if let Some(project) = &self.project {
                params["project_id"] = json!(project.id);
                params["cwd"] = json!(project.path);
            }
            if !self.config.model.trim().is_empty() {
                params["model"] = json!(self.config.model);
            }
            params["generation_options"] = json!(self.models.options);
        }
        let retry = self.chat.create_params.as_ref().filter(|old| {
            let mut old = (*old).clone();
            old.as_object_mut().unwrap().remove("request_id");
            old == params
        });
        if let Some(old) = retry {
            params = old.clone();
        } else {
            params["request_id"] = json!(uuid::Uuid::new_v4().to_string());
        }
        self.chat.create_params = Some(params.clone());
        self.chat.creating = true;
        let epoch = self.run_id;
        self.chat.tasks.push(Task::perform(
            async move {
                let created = conn.request("session.create", params).await?;
                let key = if conn.is_stock() { "stored_session_id" } else { "session_id" };
                created[key]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| tr("The gateway returned no session ID").into())
            },
            move |result| Message::Gateway(epoch, remote::Update::Created(result)),
        ));
    }
    fn gateway_control(&self, method: &'static str, mut params: Value) -> Task<Message> {
        let (Some(conn), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.as_ref()) else {
            return Task::none();
        };
        params["session_id"] = json!(sid);
        let epoch = self.run_id;
        Task::perform(
            async move { conn.request(method, params).await },
            move |result| Message::Gateway(epoch, remote::Update::Controlled(result)),
        )
    }
    pub fn rename_gateway(&self, title: String, epoch: u64) -> Result<Task<Message>, String> {
        let (Some(conn), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.clone()) else {
            return Err(tr("The chat is not connected to its profile gateway.").into());
        };
        let params = json!({"session_id":sid,"title":title.clone()});
        Ok(Task::perform(
            async move { conn.request("session.title", params).await.map(|_| title) },
            move |result| Message::Gateway(epoch, remote::Update::Renamed(result)),
        ))
    }
    pub fn set_gateway_pin(&mut self, id: String, pinned: bool) -> Result<Task<Message>, String> {
        let conn = self.chat_connection()?;
        let message_id = id.clone();
        let epoch = self.run_id;
        Ok(Task::perform(
            async move {
                conn.request("catalog.session.set", json!({"session_id":id,"pinned":pinned})).await
            },
            move |result| Message::CatalogPinned(epoch, message_id, pinned, result),
        ))
    }
    pub fn set_gateway_archive(&mut self, id: String, archived: bool) -> Result<Task<Message>, String> {
        let conn = self.chat_connection()?;
        let message_id = id.clone();
        let epoch = self.run_id;
        Ok(Task::perform(
            async move {
                conn.request("catalog.session.set", json!({"session_id":id,"archived":archived})).await
            },
            move |result| Message::CatalogSessionChanged(epoch, message_id, archived, result),
        ))
    }
    pub fn interrupt_gateway(&mut self) -> Task<Message> {
        if !self.running || !self.chat.ready {
            return Task::none();
        }
        self.stopping = true;
        self.gateway_control(
            "session.interrupt",
            json!({"execution_generation":self.chat.generation}),
        )
    }
    pub fn change_pending(&self, sid: String, id: String, action: QueueAction) -> Task<Message> {
        if self.current.as_ref().is_none_or(|c| c.id != sid) || !self.chat.ready {
            return Task::none();
        }
        let Some(entry) = self.chat.pending_queue.iter().find(|entry| entry.id == id) else {
            return Task::none();
        };
        match action {
            QueueAction::Resume if entry.status == "parked" => {
                self.gateway_control("prompt.resume_parked", json!({"admission_id":id}))
            }
            QueueAction::Cancel if matches!(entry.status.as_str(), "queued" | "parked") => {
                self.gateway_control("prompt.cancel", json!({"admission_id":id}))
            }
            QueueAction::MarkInterrupted(generation)
                if entry.status == "unknown" && entry.generation == generation =>
            {
                self.gateway_control(
                    "prompt.resolve_unknown",
                    json!({"admission_id":id,"execution_generation":generation}),
                )
            }
            _ => Task::none(),
        }
    }
    pub fn answer_gateway(&self, prompt: String, generation: u64, yes: bool) -> Task<Message> {
        if !self
            .approvals
            .iter()
            .any(|a| a.call.id == prompt && a.generation == generation)
        {
            return Task::none();
        }
        self.gateway_control(
            "approval.respond",
            json!({"prompt_id":prompt, "request_id":prompt,
            "execution_generation":generation, "choice":if yes { "once" } else { "deny" }}),
        )
    }
    pub fn submit_gateway(&mut self, prompt: String) -> Task<Message> {
        self.submit_gateway_prompt(prompt, true)
    }

    pub(super) fn submit_gateway_prompt(&mut self, prompt: String, from_composer: bool) -> Task<Message> {
        let origin = if from_composer { Origin::Composer } else { Origin::QuickEntry };
        let files = if from_composer { self.draft_files.files.clone() } else { Vec::new() };
        self.submit_gateway_message(prompt, files, origin)
    }

    /// Replay a turn from the transcript with its own prompt and attachments. It never reads the
    /// composer's draft and never consumes it: a resend is a second copy of an old turn, not a
    /// new one.
    pub(super) fn resend_turn(&mut self, turn: usize) -> Task<Message> {
        let Some(saved) = self.history.turns.get(turn) else { return Task::none(); };
        let prompt = saved.prompt.clone();
        let files = saved.attachments.clone();
        if prompt.trim().is_empty() && files.is_empty() {
            self.note(tr("This turn has nothing to resend."));
            return Task::none();
        }
        if let Some(refusal) = self.unavailable_originals(&files) {
            self.error(refusal);
            return Task::none();
        }
        self.submit_gateway_message(prompt, files, Origin::Transcript)
    }

    /// The first attached original this profile can no longer read, named for the user. A resend
    /// refuses instead of quietly becoming the text-only question.
    fn unavailable_originals(&self, files: &[mercury_engine::Attachment]) -> Option<String> {
        if files.is_empty() { return None; }
        let Some(directory) = self.current.as_ref().map(|current| current.directory.as_path()) else {
            return Some(tr("Open the chat before resending a turn with attachments").to_owned());
        };
        files.iter().find_map(|file| file.validate_snapshot(directory).err().map(|error| crate::tr_format!(
            "Cannot resend {}: {error}. Attach it again from the composer.",
            "无法重新发送 {}：{error}。请从输入框重新附加。",
            "無法重新傳送 {}：{error}。請從輸入框重新附加。",
            file.name)))
    }

    /// Submit `prompt` with exactly `files` on behalf of `origin`. A composer send reads the
    /// draft; a transcript resend hands over the old turn's own references.
    pub(super) fn submit_gateway_message(&mut self, prompt: String, files: Vec<mercury_engine::Attachment>, origin: Origin) -> Task<Message> {
        if self.chat.submitting {
            return Task::none();
        }
        if !self.chat.ready && !self.chat.pause.active() {
            self.error(tr("Wait for the chat to connect before sending."));
            return Task::none();
        }
        let (Some(conn), Some(sid), Some(current)) =
            (self.chat.connection.clone(), self.chat.sid.as_ref(), self.current.as_ref())
        else {
            return Task::none();
        };
        let mut params = json!({"session_id":sid,"text":prompt});
        if !files.is_empty() {
            params["attachments"] = json!(files);
        }
        let local = conn.route == remote::Route::Local;
        if self.chat.held.applying {
            self.note(tr("Wait for your new chat settings to apply before sending."));
            return Task::none();
        }
        if self.running && self.chat.held.blocks_queue() {
            self.note(tr("This reply keeps its model. Send when it finishes to use your new choice."));
            return Task::none();
        }
        let text_only_endpoint = if local && files.iter().any(|file| file.media_type.starts_with("image/")) {
            self.models.selected_image_support(&self.config)
                .and_then(|(endpoint, supported)| (!supported).then_some(endpoint))
        } else {
            None
        };
        let provider = self.config.clone();
        let options = self.models.options.clone();
        let explicit = self.chat.settings_explicit;
        // Retrying text after changing settings is a new intentional submission.
        // These client fields never enter the gateway wire payload.
        if local {
            params["client_model"] = json!(provider.model);
            params["client_options"] = json!(options);
            params["client_provider"] = json!(provider.base_url);
        }
        let id = self
            .chat
            .pending
            .as_ref()
            .filter(|pending| pending.params == params && pending.origin == origin)
            .map(|pending| pending.id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        self.chat.pending = Some(PendingSubmission { id: id.clone(), params: params.clone(), origin });
        self.chat.submitting = true;
        let selection = conn.select_settings();
        let sid = sid.clone();
        if local {
            params.as_object_mut().unwrap().remove("client_model");
            params.as_object_mut().unwrap().remove("client_options");
            params.as_object_mut().unwrap().remove("client_provider");
        }
        params["submission_id"] = json!(id);
        if self.running {
            params["queued"] = json!(true);
        }
        let directory = current.directory.clone();
        let hold = self.chat.pause.active().then(|| {
            self.chat.pause.hold(self.chat.detach.clone().unwrap_or_default())
        });
        if hold.is_some() { self.note(tr("Message held until the reply finishes continuing.")); }
        let epoch = self.run_id;
        Task::perform(
            async move {
                let result = async {
                if let Some(hold) = hold { hold.await?; }
                if matches!(&conn.route, remote::Route::Remote { .. }) && !files.is_empty() {
                    use base64::{Engine, engine::general_purpose::STANDARD};
                    // `image.attach_bytes` is scoped to the socket's subscription, which a reconnect
                    // drops; `prompt.submit` repairs itself, an upload did not.
                    conn.attach_session(&sid).await?;
                    let canonical = conn.uses_canonical_stock();
                    let mut staged = Vec::with_capacity(files.len());
                    for file in files {
                        let bytes = file.data(&directory).map_err(|e| crate::tr_format!("Could not stage {}: {e}", "无法暂存 {}：{e}", "無法暫存 {}：{e}", file.name))?;
                        if canonical {
                            // A canonical gateway stages an uploaded image server-side and takes the
                            // handout path on the admission; it reads no other file kind from a client.
                            if canonical_refuses_attachment(&file.media_type) {
                                return Err(crate::tr_format!("This gateway accepts image attachments only (png, jpeg, gif, webp). Remove {}.", "此网关仅接受图片附件（png、jpeg、gif、webp）。请移除 {}。", "此閘道僅接受圖片附件（png、jpeg、gif、webp）。請移除 {}。", file.name));
                            }
                            let upload = conn.request("image.attach_bytes", json!({"session_id":params["session_id"],
                                "content_base64":STANDARD.encode(bytes), "filename":file.name})).await?;
                            let path = staged_image_path(&upload)?;
                            staged.push(json!({"path":path, "mime":upload["mime"].as_str().unwrap_or(&file.media_type)}));
                        } else {
                            // A polling gateway's contract declares no `attachments` key: the array
                            // would be dropped by the rewrite and the prompt would arrive without the
                            // image, so its staged reference goes into the prompt text.
                            let upload = conn.request("file.attach", json!({"session_id":params["session_id"],
                                "name":file.name, "data_url":format!("data:{};base64,{}", file.media_type, STANDARD.encode(bytes))})).await?;
                            append_polled_attachment(&mut params, &upload, &file.name);
                        }
                    }
                    set_staged_attachments(&mut params, staged);
                }
                if local { conn.submit_selected(&sid, params, &provider, &options, selection, explicit, text_only_endpoint.as_deref()).await }
                else {
                    if conn.uses_canonical_stock() {
                        // The canonical gateway only streams `reasoning.delta` while the session's
                        // verbose reasoning mode is on; the reply's thinking pane reads it.
                        let _ = conn.request("config.set", json!({"session_id":params["session_id"],
                            "key":"show_reasoning","value":"1"})).await;
                    }
                    conn.request("prompt.submit", params).await
                }
            }.await;
                (id, result)
            },
            move |(id, result)| Message::Gateway(epoch, remote::Update::Submitted(id, result)),
        )
    }
    fn append_streamed_text(&mut self, frames: &[Value]) {
        let Some(turn) = self.history.turns.last_mut().filter(|turn| turn.status == mercury_engine::Status::Running) else { return };
        if !matches!(turn.entries.last(), Some(Entry::Assistant { calls, .. }) if calls.is_empty()) {
            turn.entries.push(Entry::Assistant { continuation: None, text: String::new(), calls: vec![] });
            if let Some(items) = self.rendered.last_mut() { items.push(Some(markdown::Content::parse(""))); }
        }
        let Some(Entry::Assistant { text, .. }) = turn.entries.last_mut() else { return };
        let start = text.len();
        let mut offset = text.encode_utf16().count() as u64;
        for frame in frames {
            let payload = &frame["payload"];
            if payload["offset"].as_u64().is_some_and(|n| n != offset) { continue; }
            if let Some(delta) = payload["text"].as_str() {
                text.push_str(delta);
                offset += delta.encode_utf16().count() as u64;
            }
        }
        if start != text.len() {
            let suffix = &text[start..];
            if let Some(Some(content)) = self.rendered.last_mut().and_then(|items| items.last_mut()) {
                content.push_str(suffix);
            }
            self.statusbar.streamed(suffix.len());
        }
    }

    /// A reasoning chunk for the reply being streamed. It creates the reply's entry when the
    /// provider thinks before it writes, so the fold sits above the text that follows.
    fn append_streamed_thinking(&mut self, frame: &Value) {
        let Some(delta) = frame["payload"]["text"].as_str().filter(|delta| !delta.is_empty()) else { return };
        let index = match self.history.turns.len().checked_sub(1) {
            Some(index) => index,
            None => return,
        };
        let turn = match self.history.turns.last_mut() {
            Some(turn) if turn.status == mercury_engine::Status::Running => turn,
            _ => return,
        };
        if !matches!(turn.entries.last(), Some(Entry::Assistant { calls, .. }) if calls.is_empty()) {
            turn.entries.push(Entry::Assistant { continuation: None, text: String::new(), calls: vec![] });
            // The text that follows streams into this slot: an empty slot, not an absent one, or the
            // reply never renders.
            if let Some(items) = self.rendered.last_mut() { items.push(Some(markdown::Content::parse(""))); }
        }
        let entry = turn.entries.len() - 1;
        self.chat.thinking.entry((index, entry)).or_default().push_str(delta);
    }

    pub fn gateway_update(&mut self, update: remote::Update) -> Task<Message> {
        use remote::Update;
        let mut followup = Task::none();
        match update {
            Update::PolicyChanged | Update::AccessWithdrawn | Update::SignedOut => {
                crate::accounts::sign_in::gateway_down(self);
                if let Some(connection) = &self.chat.connection {
                    self.machines.invalidate(&connection.route);
                }
                let signed_out = matches!(update, Update::SignedOut);
                let withdrawn = matches!(update, Update::AccessWithdrawn | Update::SignedOut);
                self.voice.stop_all();
                let draft_error = if withdrawn { None } else { self.save_draft().err() };
                if withdrawn && let Some(route) = self.chat.connection.as_ref().map(|c| c.route.clone()) {
                    if let Some(connection) = self.gateway_pool.remove(&route) { connection.close(); }
                }
                if withdrawn && let (Some(library), Some(key)) = (&self.library, self.chat.connection.as_ref().and_then(|c| c.route.view_key())) {
                    let path = remote::cache(&library.root().join("gateway-views"), &key);
                    if let Err(error) = std::fs::remove_dir_all(path) && error.kind() != std::io::ErrorKind::NotFound {
                        self.error(crate::tr_format!("Could not remove the revoked gateway cache: {error}", "无法删除已撤销访问权限的网关缓存：{error}", "無法刪除已撤銷存取權限的閘道快取：{error}"));
                    }
                }
                if let Some(detach) = self.chat.detach.take() { detach.cancel(); }
                self.run_id = self.run_id.wrapping_add(1);
                self.chat.held = Default::default();
                self.chat.sid = None; self.chat.mark_unready(); self.chat.draft_loaded = false;
                self.chat.creating = false; self.chat.create_params = None; self.chat.pending = None; self.chat.pending_plugin = None;
                self.chat.pending_queue.clear(); self.chat.submitting=false; self.chat.generation=0; self.chat.terminal_status=None; self.chat.pause=Default::default(); self.chat.quick_prompt=None;
                self.chat.scope = None; self.chat.roster_audience = None; self.chat.scopes_available = false; self.chat.audience_available = false; self.chat.remote_projects.clear();
                self.current = None; self.session = None; self.sessions.clear(); self.tabs = tabs::State::default(); self.fresh_draft = false;
                self.history = History::default(); self.composer = text_editor::Content::new(); self.archive_results = None;
                self.draft_files = attachments::DraftFiles::default(); self.approvals.clear(); self.subagents.clear();
                self.terminal.clear_context();
                self.slash.invalidate();
                self.running = false; self.stopping = false; self.rebuild_markdown();
                if signed_out { self.note(tr("Signed out of this gateway.")); }
                else if withdrawn { self.error(tr("Gateway membership was withdrawn.")); }
                else {
                    if let Some(error) = draft_error {
                        self.error(crate::tr_format!("Gateway permissions changed. Could not save your draft: {error}", "网关权限已更改，无法保存草稿：{error}", "閘道權限已變更，無法儲存草稿：{error}"));
                    } else {
                        self.note(tr("Gateway permissions changed. Select an available chat."));
                    }
                    self.list_gateway_chats();
                }
            }
            Update::HeldProviderPushed(result) => match result {
                Ok(_) => self.note(tr("Provider applied to the remote gateway")),
                Err(error) => self.models.error = Some(error),
            },
            Update::HeldSettingsApplied(refresh) => {
                self.chat.held.applying = false;
                if refresh { return self.refresh_gateway_chat(); }
            }
            Update::Configured(revision, result) => {
                if revision != self.chat.settings_revision { return Task::none(); }
                match result {
                    Ok(snapshot) => {
                        if self.chat.is_remote()
                            && let Ok(options) = serde_json::from_value(snapshot["info"]["generation_options"].clone())
                        {
                            self.chat.remote_options = options;
                        }
                        self.note(tr("Chat settings applied"));
                    }
                    Err(error) => self.error(error),
                }
            }
            Update::Created(result) => {
                self.chat.creating = false;
                match result {
                    Err(e) => {
                        if let Some(request_id) = self.chat.pending_plugin
                            .take_if(|pending| pending.epoch == self.run_id)
                            .and_then(|pending| pending.request_id)
                        {
                            self.slash.fail_skill_request(&request_id);
                        }
                        self.error(e)
                    },
                    Ok(id) => {
                        if let Some(pending)=self.chat.pending_plugin.as_mut(){
                            if pending.epoch==self.run_id && self.chat.connection.as_ref().is_some_and(|conn|Arc::ptr_eq(conn,&pending.connection)) {pending.session_id=Some(id.clone());}
                            else {self.chat.pending_plugin=None;}
                        }
                        let Some(library) = &self.library else {
                            return Task::none();
                        };
                        let summary = match self.chat.connection.as_ref().map(|c| &c.route) {
                            Some(remote::Route::Remote { .. }) => {
                                remote::remote_summary(library.root(), &self.chat.connection.as_ref().unwrap().route.view_key().unwrap(), &json!({"id":id, "project_id":self.chat.scope}))
                            }
                            _ => library.session(&id).ok(),
                        };
                        if let Some(summary) = summary {
                            self.open_gateway_chat(summary);
                            // The row belongs to the listing the host serves, not only to the tab.
                            self.list_gateway_chats();
                        } else {
                            self.error(tr("The new session is missing from the selected profile."));
                        }
                    }
                }
            }
            Update::Listed(result) => {
                let Ok(rows) = result else {
                    if let Err(e) = result {
                        if e.contains("TLS_CERT_REQUIRED:") || !self.chat.is_remote() || self.chat.connected() {
                            self.error(e);
                        }
                    }
                    return Task::none();
                };
                if self.chat.is_remote() && !self.chat.connected() { return Task::none(); }
                let Some(library) = &self.library else {
                    return Task::none();
                };
                if let Some(view_key) = self.chat.route_key() {
                    let (audience_available, scopes_available) = scope_flags(&rows);
                    self.chat.audience_available = audience_available;
                    self.chat.scopes_available = scopes_available;
                    let stock = self.chat.connection.as_ref().is_some_and(|conn| conn.is_stock());
                    // A stored listing is a resume inventory: it leaves out the session this
                    // connection has open (measured on a live agent: 104 rows, 103 after resuming
                    // one). Keep the open chat's own row, its position and its folder, or the page
                    // that follows a click deletes the only way back to the chat on screen.
                    let kept = keep_open_row(self.current.as_ref(), &self.sessions, &self.chat.remote_workspaces);
                    let search = self.search.trim().to_lowercase();
                    let sessions: Vec<_> = rows["sessions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|row| !self.chat.audience_available || remote::in_project_scope(row,None)
                            || row["project_id"].as_str().is_some_and(|id| remote::in_project_scope(row,Some(id))))
                        .filter(|row| match (stock, search.as_str()) {
                            (true, query) if !query.is_empty() => [row["title"].as_str(), row["preview"].as_str()]
                                .into_iter().flatten().any(|text| text.to_lowercase().contains(query)),
                            _ => true,
                        })
                        .filter_map(|row| remote::remote_summary(library.root(), &view_key, row))
                        .collect();
                    self.chat.remote_workspaces = match stock {
                        true => rows["sessions"].as_array().into_iter().flatten()
                            .filter_map(|row| Some((row["id"].as_str()?.to_owned(),
                                row["workspace"].as_str().or_else(|| row["cwd"].as_str())?.to_owned())))
                            .filter(|(_, workspace)| has_workspace(workspace))
                            .collect(),
                        false => Default::default(),
                    };
                    if self.chat.scopes_available {
                        for id in sessions.iter().filter_map(|s| s.project_id.as_ref()) {
                            if !self.chat.remote_projects.iter().any(|(known, _)| known == id) { self.chat.remote_projects.push((id.clone(), crate::tr_format!("Project {}", "项目 {}", "專案 {}", id.chars().take(8).collect::<String>()))); }
                        }
                        self.sessions = remote::scoped_sessions(sessions, self.chat.scope.as_deref());
                    } else { self.chat.scope = None; self.sessions = sessions; }
                    if stock {
                        self.sessions.retain(|session| match self.archive_filter {
                            ArchiveFilter::Active => !session.archived,
                            ArchiveFilter::Archived => session.archived,
                            ArchiveFilter::All => true,
                        });
                        // The open chat keeps its row - where it was, in the folder it was in - but
                        // only where the list would show it: a search and the archive view still
                        // decide what the sidebar lists.
                        if let Some((row, index, workspace)) = kept
                            && search.is_empty()
                            && match self.archive_filter {
                                ArchiveFilter::Active => !row.archived,
                                ArchiveFilter::Archived => row.archived,
                                ArchiveFilter::All => true,
                            }
                            && !self.sessions.iter().any(|session| session.id == row.id)
                        {
                            let at = index.min(self.sessions.len());
                            self.sessions.insert(at, row.clone());
                            if self.chat.remote_workspaces.get(&row.id).is_none()
                                && let Some(workspace) = workspace
                            {
                                self.chat.remote_workspaces.insert(row.id.clone(), workspace);
                            }
                        }
                    }
                    // Launch lists before creating, so a window with no chat to reopen gets a new
                    // one in the scope the gateway reports. Without it the composer can never send.
                    if self.current.is_none() && self.chat.roster_audience.is_none() {
                        self.create_gateway_chat();
                    }
                    if self.chat.ready && let Some(current) = &self.current
                        && let Some(summary) = self.sessions.iter().find(|summary| summary.id == current.id).cloned() {
                        self.tabs.activate(&summary, self.fresh_draft); self.current = Some(summary);
                    }
                }
            }
            Update::StockProfiles(result) => match result {
                Ok(profiles) => self.connections.stock_profiles = profiles,
                Err(error) if self.chat.connected() => self.error(error),
                Err(_) => {}
            },
            Update::Projects(result) => {
                if let Ok(rows) = result {
                    for row in rows["projects"].as_array().into_iter().flatten() {
                        if let (Some(id), Some(name)) = (row["id"].as_str(), row["name"].as_str()) {
                            if let Some(project) = self.chat.remote_projects.iter_mut().find(|(known, _)| known == id) { project.1 = name.into(); }
                            else { self.chat.remote_projects.push((id.into(), name.into())); }
                        }
                    }
                }
            }
            Update::Snapshot(snapshot) => {
                let was_running = self.running;
                let was_ready = self.chat.ready;
                if matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    if !remote::snapshot_in_scope(&snapshot,self.chat.scope.as_deref(),self.chat.roster_audience.as_ref(),self.chat.audience_available) {
                        return self.gateway_update(Update::PolicyChanged);
                    }
                }
                if let Some(tasks) = snapshot["delegations"].as_array() {
                    self.subagents = tasks.iter().filter_map(|task| {
                        serde_json::from_value::<mercury_engine::subagents::Progress>(task.clone()).ok()
                    }).collect();
                }
                if self.chat.is_remote() {
                    self.chat.remote_model = snapshot["info"]["model"].as_str()
                        .filter(|model| !model.is_empty()).map(str::to_owned);
                    self.chat.remote_provider_kind = serde_json::from_value(snapshot["info"]["provider_kind"].clone()).ok();
                    self.chat.remote_options = serde_json::from_value(snapshot["info"]["generation_options"].clone()).unwrap_or_default();
                }
                let mut keep_typed = false;
                if !self.chat.draft_loaded && matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    // Text typed while the chat was connecting is newer than the saved draft, and
                    // autosave skipped it, so it stays and is saved now.
                    let typed = !self.composer.text().trim().is_empty();
                    if let Some(current) = &self.current && !typed {
                        let draft = std::fs::read_to_string(current.directory.join("draft.txt")).unwrap_or_default();
                        self.composer = text_editor::Content::with_text(&draft);
                        self.advance_draft_epoch();
                    }
                    if let Some(current) = &self.current {
                        // Keep in-flight work if we kept the user's new text.
                        self.draft_files.files = attachments::DraftFiles::load(&current.directory).unwrap_or_default().files;
                    }
                    self.chat.draft_loaded = true;
                    keep_typed = typed;
                }
                let mut history = match remote::history(&snapshot) {
                    Ok(h) => h,
                    Err(e) => {
                        self.chat.approval = Default::default();
                        self.error(e);
                        return Task::none();
                    }
                };
                self.chat.approval.snapshot(self.chat.sid.as_deref(), &snapshot);
                self.chat.ready = true;
                if keep_typed && let Err(error) = self.save_draft() { self.error(error); }
                if !was_ready { self.list_gateway_chats(); }
                if !was_ready && self.bots.roster && self.chat.is_remote() {
                    let task=super::bots::update_remote(self,super::bots::Action::RemoteRefresh); self.chat.tasks.push(task);
                }
                if !was_running { self.sync_terminal_context(); }
                self.chat.generation = snapshot["execution_generation"]
                    .as_u64()
                    .or(snapshot["info"]["execution_generation"].as_u64())
                    .unwrap_or_default();
                self.running = snapshot["running"].as_bool().unwrap_or(false);
                self.chat.pause.snapshot(self.chat.generation, self.running);
                let pending = snapshot["pending"].as_array().into_iter().flatten();
                self.chat.pending_queue = pending
                    .clone()
                    .filter_map(|p| {
                        let status = p["status"].as_str()?;
                        if status == "started" {
                            return None;
                        }
                        Some(Queued {
                            id: p["admission_id"].as_str()?.into(),
                            status: status.into(),
                            text: p["text"].as_str().unwrap_or_default().into(),
                            generation: p["execution_generation"].as_u64().unwrap_or(0),
                        })
                    })
                    .collect();
                if let Some(active) = pending.into_iter().find(|p| p["status"] == "started")
                    && active["turn_index"].as_u64() == Some(history.turns.len() as u64)
                    && let Some(prompt) = active["text"].as_str()
                {
                    history.turns.push(mercury_engine::Turn { message_times: vec![],
                        prompt: prompt.into(),
                        model: active["model"].as_str().unwrap_or_default().into(),
                        context: String::new(),
                        attachments: serde_json::from_value(active["attachments"].clone())
                            .unwrap_or_default(),
                        entries: vec![],
                        status: mercury_engine::Status::Running,
                    });
                }
                if snapshot.get("native_history").is_none()
                    && !self.running
                    && let Some((gen_id, status)) = &self.chat.terminal_status
                    && *gen_id == self.chat.generation
                    && let Some(last) = history.turns.last_mut()
                {
                    last.status = status.clone();
                }
                if self.running && !was_running {
                    self.statusbar.turn_started();
                }
                if !self.running {
                    self.stopping = false;
                    if was_running {
                        self.statusbar.turn_finished();
                        self.refresh_sessions();
                    }
                }
                self.accept_snapshot(history);
                let plugin= self.chat.sid.clone().map(|sid|self.dispatch_pending_plugin(&sid)).unwrap_or_else(Task::none);
                if was_running && !self.running && let Some(sid) = self.chat.sid.clone()
                    && self.history.turns.last().is_some_and(|turn| turn.status == mercury_engine::Status::Complete
                        && turn.entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if !text.trim().is_empty()))) {
                    super::starter::note_finished(self, &sid);
                }
                let reply = if was_running && !self.running { self.read_finished_reply() } else { Task::none() };
                let scroll = if self.follow_stream { self.schedule_chat_scroll_restore() } else { Task::none() };
                followup = Task::batch([plugin, super::slash::refresh(self), reply, scroll]);
                // A resume re-anchors the goal row, but only a read tells what the owner holds now.
                followup = Task::batch([followup, self.refresh_goal()]);
                self.approvals = snapshot["prompts"]
                    .as_array()
                    .map(|v| v.iter().collect::<Vec<_>>())
                    .unwrap_or_else(|| snapshot.get("pending_approval").into_iter().collect())
                    .into_iter()
                    .filter_map(|p| {
                        let id = p["prompt_id"].as_str().or(p["request_id"].as_str())?;
                        Some(Approval {
                            generation: p["execution_generation"]
                                .as_u64()
                                .unwrap_or(self.chat.generation),
                            call: ToolCall {
                                id: id.into(),
                                name: p["tool_name"].as_str().unwrap_or("tool").into(),
                                arguments: p["command"]
                                    .as_str()
                                    .or(p["description"].as_str())
                                    .unwrap_or_default()
                                    .into(),
                            },
                        })
                    })
                    .collect();
                self.fresh_draft = still_draft(self.fresh_draft, self.history.turns.is_empty(), self.running);
                self.refresh_archived_availability();
                if let Some(prompt) = self.chat.quick_prompt.take() {
                    return self.send_prompt(prompt, false);
                }
            }
            Update::Deltas(frames) => self.append_streamed_text(&frames),
            Update::Event(frame) => {
                let p = &frame["payload"];
                match frame["type"].as_str().unwrap_or_default() {
                    "message.start" => self.chat.pause.started(),
                    "message.complete" => {
                        let generation = remote::frame_generation(&frame, self.chat.generation);
                        if generation >= self.chat.generation
                            && let Some(status) = remote::terminal_status(p)
                        {
                            if self.chat.terminal_status.as_ref().is_none_or(|(cached, _)| generation >= *cached) {
                                self.chat.terminal_status = Some((generation, status.clone()));
                                self.chat.pause.completed(status == mercury_engine::Status::Interrupted && p["paused"] == true, frame["execution_generation"].as_u64());
                            }
                            if generation != self.chat.generation {
                                return Task::none();
                            }
                            if let Some(turn) = self.history.turns.last_mut() {
                                turn.status = status.clone();
                            }
                            if let mercury_engine::Status::Failed(e) = status {
                                self.error(e);
                            }
                        }
                        // A goal turn may have parked, paused or achieved the goal.
                        followup = Task::batch([followup, self.refresh_goal()]);
                    }
                    "message.error" | "error" => {
                        self.error(p["message"].as_str().unwrap_or(tr("Gateway request failed")))
                    }
                    "message.warning" => {
                        if let Some(message) = p["message"].as_str() {
                            self.note(message);
                        }
                    }
                    // A steer or redirect closes the streamed segment; the engine records it as a user
                    // entry, and the reply that follows restarts its offsets in a new assistant entry.
                    "message.correction" => {
                        if let Some(turn) = self.history.turns.last_mut()
                            .filter(|t| t.status == mercury_engine::Status::Running)
                        {
                            turn.entries.push(Entry::User { text: p["text"].as_str().unwrap_or_default().into() });
                            if let Some(items) = self.rendered.last_mut() {
                                items.push(None);
                            }
                        }
                    }
                    "message.delta" => self.append_streamed_text(std::slice::from_ref(&frame)),
                    "reasoning.delta" | "reasoning.available" | "thinking.delta" =>
                        self.append_streamed_thinking(&frame),
                    "session.usage" => self.statusbar.usage_reported(&p["usage"]),
                    "memory.recall" => {
                        if let Ok(status) = serde_json::from_value(p.clone()) {
                            self.show_memory_recall(status);
                        }
                    }
                    "subagent.progress" => {
                        if let Ok(progress) =
                            serde_json::from_value::<mercury_engine::subagents::Progress>(p.clone())
                        {
                            if let Some(old) =
                                self.subagents.iter_mut().find(|s| s.id == progress.id)
                            {
                                *old = progress;
                            } else {
                                self.subagents.push(progress);
                            }
                        }
                    }
                    // The owner pushed the goal and loop it now holds; no extra read is needed.
                    _ => self.accept_other_event(&frame),
                }
            }
            Update::Offline(e) => {
                crate::accounts::sign_in::gateway_down(self);
                if matches!(self.chat.connection.as_ref().map(|c| &c.route), Some(remote::Route::Remote { .. })) {
                    if self.chat.ready { let _ = self.save_draft(); }
                    self.bots.clear_remote();
                    self.history = History::default(); self.rebuild_markdown(); self.chat.thinking.clear();
                    self.approvals.clear(); self.subagents.clear(); self.sessions.clear();
                    self.chat.pending_queue.clear(); self.chat.pending_plugin=None; self.chat.quick_prompt=None;
                    if !self.chat.pause.active() { self.chat.pending=None; self.chat.submitting=false; }
                    self.composer = text_editor::Content::new(); self.draft_files = attachments::DraftFiles::default();
                    self.advance_draft_epoch();
                    self.tabs = tabs::State::default();
                    self.terminal.clear_context();
                    if let Some(current) = &mut self.current { current.title = "New chat".into(); }
                    self.chat.draft_loaded = false;
                }
                self.chat.mark_unready();
                self.error(e);
            }
            Update::Renamed(result) => {
                match result {
                    Ok(title) => {
                        if let Some(current) = &mut self.current { current.title = title.clone(); }
                        for summary in &mut self.sessions {
                            if self.current.as_ref().is_some_and(|current| current.id == summary.id) {
                                summary.title = title.clone();
                            }
                        }
                        self.rename = None;
                        self.refresh_sessions();
                        self.note(tr("Chat renamed"));
                    }
                    Err(error) => self.error(crate::tr_format!("Could not rename chat: {error}", "无法重命名聊天：{error}", "無法重新命名聊天：{error}")),
                }
            }
            Update::Controlled(result) => {
                if let Err(e) = result {
                    self.stopping = false;
                    self.error(e);
                }
            }
            Update::Submitted(id, result) => {
                self.chat.submitting = false;
                let capture = self.chat.pending.as_ref().filter(|pending| pending.id == id && pending.origin == Origin::QuickEntry)
                    .and_then(|pending| Some((pending.params["text"].as_str()?.to_owned(), pending.id.clone(), pending.params.clone())));
                if let Err(e) = result {
                    // Quick Entry closed when it sent; offer the capture there again.
                    if let Some((prompt, id, params)) = capture {
                        self.quick_entry.keep_for_retry(quick_entry::Retry {
                            prompt,
                            route: self.chat.connection.as_ref().map(|connection| connection.route.clone()),
                            session: self.current.as_ref().map(|current| current.id.clone()),
                            submission: Some((id, params)),
                        });
                    }
                    self.error(e);
                    return Task::none();
                }
                if capture.is_some() { self.quick_entry.delivered(); }
                if let Some(pending) = self.chat.pending.take()
                    && pending.id == id
                {
                    let same_files = pending.params
                        .get("attachments")
                        .cloned()
                        .unwrap_or_else(|| json!([]))
                        == json!(self.draft_files.files);
                    if pending.origin == Origin::Composer
                        && pending.params["text"].as_str() == Some(self.composer.text().trim())
                        && same_files
                    {
                        self.composer = text_editor::Content::new();
                        self.clear_draft_files();
                        self.advance_draft_epoch();
                        if let Err(e) = self.save_draft() {
                            self.error(e);
                        }
                    }
                    self.fresh_draft = false;
                    if let Some(current) = &self.current {
                        self.tabs.committed(&current.id);
                    }
                    self.save_tabs();
                }
            }
        }
        followup
    }
}

fn dispatch_plugin_command(connection:Arc<remote::Connection>,session_id:String,epoch:u64,name:String,args:String,request_id:Option<String>)->Task<Message>{
    let target=connection.clone();let target_session=session_id.clone();
    let response_id=request_id.clone();
    Task::perform(async move{
        let mut params=json!({"session_id":session_id,"command":format!("/{name} {args}").trim_end()});
        if let Some(request_id)=request_id {params["request_id"]=json!(request_id);}
        connection.request("slash.exec",params).await
    }, move |result|Message::Slash(match response_id {
        Some(request_id)=>super::slash::Action::SkillFinished(target,target_session,epoch,request_id,result),
        None=>super::slash::Action::PluginFinished(target,target_session,epoch,result),
    }))
}


#[cfg(test)]
mod transcript_resend_tests;

#[cfg(test)]
mod remote_settings_tests;

#[cfg(test)]
#[test]
fn project_scopes_need_the_audience_surface() {
    let flags = |audience: bool, projects: bool| scope_flags(&json!({
        "audience_available": audience, "project_scope_available": projects
    }));
    assert_eq!(flags(true, true), (true, true));
    assert_eq!(flags(true, false), (true, false));
    assert_eq!(flags(false, true), (false, false), "projects ride the audience surface");
    assert_eq!(flags(false, false), (false, false));
}

#[cfg(test)]
#[test]
fn a_draft_belongs_to_an_empty_local_session_only() {
    assert!(draft_after_open(true, false), "an empty local session is a draft");
    assert!(!draft_after_open(true, true), "a remote chat exists on the backend, so it is no draft");
    assert!(!draft_after_open(false, false), "a chat with turns is no draft");

    assert!(still_draft(true, true, false), "nothing said yet, nothing running");
    assert!(!still_draft(false, true, false), "it was not a draft");
    assert!(!still_draft(true, false, false), "it has turns now");
    assert!(!still_draft(true, true, true), "a running turn is not a draft");
}

#[cfg(test)]
#[test]
fn a_workspace_group_needs_a_named_path() {
    assert!(has_workspace("/srv/alpha"));
    assert!(!has_workspace(""));
    assert!(!has_workspace("   "));
}

#[cfg(test)]
mod thinking_tests {
    use super::*;

    #[test]
    fn a_reasoning_delta_lands_beside_the_reply_and_not_in_it() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.history.turns.push(mercury_engine::Turn {
                message_times: vec![],
                prompt: "question".into(), context: String::new(), model: "fixture".into(),
                attachments: vec![], entries: vec![], status: mercury_engine::Status::Running,
            });
            app.rebuild_markdown();
            let frame = |kind: &'static str, text: &str| json!({"type": kind, "payload": {"text": text}});
            let _ = app.gateway_update(remote::Update::Event(frame("reasoning.delta", "weighing the options")));
            let _ = app.gateway_update(remote::Update::Event(frame("message.delta", "the answer")));
            let turn = app.history.turns.last().unwrap();
            assert!(matches!(&turn.entries[..], [Entry::Assistant { text, .. }] if text == "the answer"),
                "the reply holds only its own text, so the model's reasoning never reads as output");
            assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("weighing the options"),
                "the reasoning is kept beside the reply, where the folded pane reads it");
        });
    }

    #[test]
    fn a_completed_reasoning_block_still_shows_when_no_text_streams() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Mercury::new();
            app.history.turns.push(mercury_engine::Turn {
                message_times: vec![],
                prompt: "question".into(), context: String::new(), model: "fixture".into(),
                attachments: vec![], entries: vec![], status: mercury_engine::Status::Running,
            });
            app.rebuild_markdown();
            let event = json!({"type": "reasoning.available", "payload": {"text": "the whole block"}});
            let _ = app.gateway_update(remote::Update::Event(event));
            assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("the whole block"),
                "a non-streaming provider's block is the same fold");
            assert!(matches!(&app.history.turns.last().unwrap().entries[..], [Entry::Assistant { .. }]),
                "reasoning alone still opens the reply it belongs to");
        });
    }
}

/// The admission carries the images staged for it; a message with none carries no key at all.
fn set_staged_attachments(params: &mut Value, staged: Vec<Value>) {
    if staged.is_empty() { return; }
    params["attachments"] = Value::Array(staged);
}

/// The path a canonical gateway reports for a staged image, which the admission hands back.
fn staged_image_path(upload: &Value) -> Result<&str, String> {
    upload["path"].as_str().filter(|path| !path.is_empty())
        .ok_or_else(|| tr("The gateway returned no staged image path").to_owned())
}

/// A canonical gateway stages images only: any other file kind is named in the refusal instead of
/// being uploaded and dropped.
fn canonical_refuses_attachment(media_type: &str) -> bool { !media_type.starts_with("image/") }

/// A polling gateway stages an attachment with `file.attach` and keeps the reference in the prompt:
/// its contract declares no `attachments` array for the rewrite to forward. The gateway's own
/// `ref_text` names the staged file when it sends one; a gateway that only acknowledges the upload
/// still gets the mention, built from the file's own name, so the prompt never loses the attachment.
fn append_polled_attachment(params: &mut Value, upload: &Value, name: &str) {
    let reference = upload["ref_text"].as_str().filter(|reference| !reference.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("@file:{name}"));
    let text = params["text"].as_str().unwrap_or_default();
    params["text"] = json!(format!("{text}\n{reference}"));
}

#[cfg(test)]
mod open_and_attach_tests {
    use super::*;
    use crate::interaction_tests::isolated_ui_test;

    #[test]
    fn only_an_upload_that_staged_something_is_attached_to_the_admission() {
        let mut params = json!({"text":"Summarize"});
        set_staged_attachments(&mut params, vec![]);
        assert!(params.get("attachments").is_none(), "a message with no staged image carries no key");

        set_staged_attachments(&mut params, vec![json!({"path":"/tmp/a.png","mime":"image/png"})]);
        assert_eq!(params["attachments"], json!([{"path":"/tmp/a.png","mime":"image/png"}]));
    }

    #[test]
    fn a_staged_image_needs_a_path() {
        assert_eq!(staged_image_path(&json!({"path":"/tmp/a.png","mime":"image/png"})).unwrap(), "/tmp/a.png");
        assert!(staged_image_path(&json!({"path":""})).is_err(), "an empty path is no path");
        assert!(staged_image_path(&json!({"mime":"image/png"})).is_err(), "a missing path is no path");
    }

    #[test]
    fn a_canonical_gateway_takes_images_and_names_any_other_file() {
        for image in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
            assert!(!canonical_refuses_attachment(image), "{image} is an image");
        }
        for other in ["text/plain", "application/pdf", "image", ""] {
            assert!(canonical_refuses_attachment(other), "{other} is not one this gateway stages");
        }
    }

    #[test]
    fn a_polled_attachment_lands_in_the_prompt_text() {
        let mut params = json!({"text":"Summarize"});
        append_polled_attachment(&mut params, &json!({"ref_text":"@file:one.png"}), "one.png");
        assert_eq!(params["text"], "Summarize\n@file:one.png", "the gateway's own reference is used");

        let mut bare = json!({"text":"Summarize"});
        append_polled_attachment(&mut bare, &json!({"attached":true}), "two.png");
        assert_eq!(bare["text"], "Summarize\n@file:two.png",
            "an upload the gateway only acknowledges still names the file in the prompt");

        let mut empty = json!({"text":"Summarize"});
        append_polled_attachment(&mut empty, &json!({"ref_text":""}), "three.png");
        assert_eq!(empty["text"], "Summarize\n@file:three.png", "an empty reference falls back to the name");
    }

    fn reasoning_frame(text: &str) -> serde_json::Value {
        json!({"payload": {"text": text}})
    }

    #[test]
    fn reasoning_lands_only_on_the_running_reply() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let turn = mercury_engine::Turn {
                attachments: vec![], message_times: vec![], prompt: "p".into(), context: String::new(),
                model: "m".into(), entries: vec![], status: mercury_engine::Status::Running,
            };
            app.history.turns.push(turn);
            app.rendered.push(vec![]);

            app.append_streamed_thinking(&reasoning_frame("planning the answer"));
            assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("planning the answer"),
                "a running reply keeps its reasoning");
            assert_eq!(app.rendered[0].len(), 1, "the reply gets a slot for the text that follows");

            app.history.turns[0].status = mercury_engine::Status::Complete;
            app.append_streamed_thinking(&reasoning_frame("too late"));
            assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("planning the answer"),
                "a finished turn takes no more reasoning");

            app.history.turns.clear();
            app.append_streamed_thinking(&reasoning_frame("nowhere to land"));
            assert!(app.chat.thinking.get(&(0, 0)).map(String::as_str) == Some("planning the answer"),
                "a frame with no turn changes nothing");
        });
    }

    #[test]
    fn renaming_the_open_chat_keeps_its_thinking() {
        isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let chat = app.library.as_ref().unwrap().create_session(None, Some("First")).unwrap();
            app.open_gateway_chat(chat.clone());
            app.chat.ready = true;
            app.chat.thinking.insert((0, 0), "pondering the first turn".into());

            // A rename re-opens the chat already on screen: nothing about it changes.
            app.open_gateway_chat(chat.clone());
            assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("pondering the first turn"),
                "the open chat's thinking survives a rename");

            let other = app.library.as_ref().unwrap().create_session(None, Some("Second")).unwrap();
            app.open_gateway_chat(other);
            assert!(app.chat.thinking.is_empty(), "another chat starts without the last one's thinking");
        });
    }
}

#[cfg(test)]
mod kept_row_tests {
    use super::*;

    fn summary(root: &std::path::Path, id: &str) -> SessionSummary {
        remote::remote_summary(root, "fixture", &json!({"id": id, "title": id})).unwrap()
    }

    #[test]
    fn a_listing_that_omits_the_open_chat_keeps_its_row_place_and_folder() {
        let root = tempfile::tempdir().unwrap();
        let rows = vec![summary(root.path(), "a"), summary(root.path(), "b"), summary(root.path(), "open")];
        let mut workspaces = std::collections::HashMap::new();
        workspaces.insert("open".to_owned(), "/srv/data".to_owned());
        let open = summary(root.path(), "open");
        let (row, index, workspace) = keep_open_row(Some(&open), &rows, &workspaces).unwrap();
        assert_eq!((row.id.as_str(), index, workspace.as_deref()), ("open", 2, Some("/srv/data")),
            "the row comes back where it was, in the folder it was in");

        let page = vec![summary(root.path(), "a"), summary(root.path(), "b")];
        let (row, index, workspace) = keep_open_row(Some(&open), &page, &workspaces).unwrap();
        assert_eq!((row.id.as_str(), index), ("open", 0));
        assert_eq!(workspace.as_deref(), Some("/srv/data"));

        assert!(keep_open_row(None, &rows, &workspaces).is_none(), "no open chat, nothing to keep");
        let mut roster = summary(root.path(), "group");
        roster.roster_audience = Some(mercury_library::RosterAudience::Group { group_id: "g1".into() });
        assert!(keep_open_row(Some(&roster), &rows, &workspaces).is_none(),
            "a roster chat belongs to its roster list, not the general one");
    }
}

use approval_mode::goal::{Action, Op, Reply, Request, now_ms};

/// The app plus a pooled connection for the goal fixtures: they must not name the app type
/// themselves, or the architecture scan counts this module as another dependent of the root hub.
#[cfg(test)]
pub(super) fn goal_test_app() -> (Mercury, Arc<remote::Connection>) {
    let (mut app, _) = Mercury::new();
    app.chat.tasks.clear();
    let root = app.library.as_ref().unwrap().root().to_owned();
    connections::save_test_token(&root, "http://127.0.0.1:1", "fixture").unwrap();
    let route = remote::Route::remote(&root, "http://127.0.0.1:1", "").unwrap();
    let connection = app.pooled_gateway(root, route);
    app.chat.tasks.clear();
    (app, connection)
}

impl Mercury {
    fn goal_owns(&self, request: &Request) -> bool {
        request.epoch == self.run_id
            && self.chat.sid.as_deref() == Some(request.sid.as_str())
            && self.chat.ready
            && self
                .chat
                .connection
                .as_ref()
                .is_some_and(|connection| Arc::ptr_eq(connection, &request.connection))
    }

    /// Re-read the selected chat's goal. A native Mercury gateway serves the call; a stock one
    /// has no session control, so the row stays absent there.
    pub(crate) fn refresh_goal(&mut self) -> Task<Message> {
        let (Some(connection), Some(sid)) = (self.chat.connection.clone(), self.chat.sid.clone())
        else {
            return Task::none();
        };
        if !self
            .chat
            .goal
            .may_read(self.chat.ready, connection.is_open(), connection.is_stock())
        {
            return Task::none();
        }
        let request = Arc::new(Request {
            connection,
            epoch: self.run_id,
            sid,
            revision: String::new(),
            cancel: CancellationToken::new(),
        });
        self.chat.goal.target = Some((request.sid.clone(), request.epoch));
        self.chat.goal.reading = Some(request.clone());
        Task::perform(
            async move {
                let result = request
                    .connection
                    .request("session.control.read", json!({"session_id": request.sid}))
                    .await;
                Reply { request, op: Op::Read, result }
            },
            |reply| Message::Goal(Action::Finished(reply)),
        )
    }

    /// Dismiss the selected goal once. Only a fresh snapshot of an idle goal offers this, and the
    /// sent revision is the one the gateway rechecks before it clears anything.
    pub(crate) fn dismiss_goal(&mut self) -> Task<Message> {
        let now = now_ms();
        let (Some(connection), Some(sid)) =
            (self.chat.connection.clone(), self.chat.sid.clone())
        else {
            return Task::none();
        };
        let Some(revision) = self
            .chat
            .goal
            .dismissal(&sid, self.run_id, now, self.running, self.chat.ready)
        else {
            return Task::none();
        };
        let request = Arc::new(Request {
            connection,
            epoch: self.run_id,
            sid,
            revision,
            cancel: CancellationToken::new(),
        });
        self.chat.goal.pending = Some(request.clone());
        Task::perform(
            async move {
                let params = json!({
                    "session_id": request.sid,
                    "action": "goal.clear",
                    "args": {"revision": request.revision},
                });
                let result = request.connection.request("session.control", params).await;
                Reply { request, op: Op::Clear, result }
            },
            |reply| Message::Goal(Action::Finished(reply)),
        )
    }

    /// Event kinds the transcript dispatch does not name itself. The owner's pushed control
    /// snapshot is applied here, so the dispatch's default arm stays one arm.
    pub(crate) fn accept_other_event(&mut self, frame: &Value) {
        if frame["type"] == "session.control.update" {
            self.accept_goal_event(&frame["payload"]);
        }
    }

    /// A `session.control` snapshot the gateway pushed for this chat.
    pub(crate) fn accept_goal_event(&mut self, payload: &Value) {
        let Some(sid) = self.chat.sid.clone() else {
            return;
        };
        self.chat.goal.learn(payload, &sid, self.run_id, now_ms());
    }

    pub(crate) fn finish_goal(&mut self, reply: Reply) -> Task<Message> {
        let Reply { request, op, result } = reply;
        match op {
            Op::Read => {
                if !self
                    .chat
                    .goal
                    .reading
                    .as_ref()
                    .is_some_and(|reading| Arc::ptr_eq(reading, &request))
                {
                    return Task::none();
                }
                self.chat.goal.reading = None;
                if !self.goal_owns(&request) {
                    return Task::none();
                }
                match result {
                    Ok(value) => self
                        .chat
                        .goal
                        .learn(&value, &request.sid, request.epoch, now_ms()),
                    Err(error) => self.chat.goal.failed(error),
                }
            }
            Op::Clear => {
                if !self
                    .chat
                    .goal
                    .pending
                    .as_ref()
                    .is_some_and(|pending| Arc::ptr_eq(pending, &request))
                {
                    return Task::none();
                }
                self.chat.goal.pending = None;
                if !self.goal_owns(&request) {
                    return Task::none();
                }
                match result {
                    Ok(value) => {
                        self.chat
                            .goal
                            .learn(&value, &request.sid, request.epoch, now_ms());
                        self.note(crate::tr_format!("Goal dismissed", "目标已关闭", "目標已關閉"));
                    }
                    Err(error) => {
                        // Withhold the action until a read answers again.
                        self.chat.goal.error = Some(error.clone());
                        self.error(error);
                        return self.refresh_goal();
                    }
                }
            }
        }
        Task::none()
    }

    pub(crate) fn update_goal(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Tick => {
                let now = now_ms();
                if self
                    .chat
                    .goal
                    .should_read(self.chat.session_id(), self.run_id, now)
                {
                    return self.refresh_goal();
                }
                Task::none()
            }
            Action::Dismiss => self.dismiss_goal(),
            Action::Finished(reply) => self.finish_goal(reply),
        }
    }
}
