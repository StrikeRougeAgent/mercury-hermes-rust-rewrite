//! Native settings for the current profile. Apply validates a merged settings
//! record and commits only the controls edited on this page.
use crate::i18n::tr;
use crate::appearance::text;
use super::{Mercury, Message, settings::View, ui};
use mercury_engine::settings::{MemoryProvider, PERSONALITIES, ProfileSettings};
#[cfg(feature = "reliquary")]
use mercury_reliquary_plugin::{EmbeddingNormalization, HostedEmbeddingSettings, HostedModelRoute, HostedSwitchboardConfig, ModelSlot};
use mercury_library::{ArchiveFilter,Library,SessionQuery,SessionSource,SessionSummary};
use iced::{Alignment, Element, Fill, Task, widget::{button,column,container,pick_list,row,text_input,Space}};
use std::{collections::BTreeMap,path::{Path,PathBuf},process::Child};
#[cfg(target_os = "macos")]
use std::process::Command;

#[derive(Clone,Copy,PartialEq,Eq)]
enum Kind { Text, Count, Check, Personality, Directory }
#[derive(Clone, Copy)]
struct Field { page:View, key:&'static str, label:&'static str, description:&'static str, kind:Kind }
const fn field(page:View,key:&'static str,label:&'static str,description:&'static str,kind:Kind)->Field{Field{page,key,label,description,kind}}
const FIELDS:&[Field]=&[
    field(View::Chat,"prompt_history_suggestions","Prompt suggestions","Complete what you type from prompts you sent before, on any surface. A suggestion only edits the draft until you accept it.",Kind::Check),
    field(View::Chat,"timezone","Timezone","Timezone for the agent and local clock. Leave blank for the system default.",Kind::Text),
    field(View::Workspace,"default_directory","Default project folder","Working directory for new chats outside a selected project.",Kind::Directory),
    field(View::Workspace,"file_read_max_chars","File read character limit","Maximum characters returned by one file read.",Kind::Count),
    field(View::Memory,"memory_enabled","Agent notes","Keep agent notes in MEMORY.md.",Kind::Check),
    field(View::Memory,"memory_char_limit","Memory character limit","Maximum combined length of agent memory entries.",Kind::Count),
    field(View::Memory,"user_profile_enabled","User notes","Keep preference notes in USER.md.",Kind::Check),
    field(View::Memory,"user_char_limit","User profile character limit","Maximum combined length of user profile entries.",Kind::Count),
    field(View::Safety,"redact_secrets","Redact secrets","Mask detected credentials in text sent to the model.",Kind::Check),
    field(View::Safety,"approval_timeout","Approval timeout","Seconds to wait for a response before declining a tool request.",Kind::Count),
    field(View::Safety,"checkpoints_enabled","Filesystem checkpoints","Create rollback snapshots before approved native file writes.",Kind::Check),
    field(View::Safety,"checkpoint_max_snapshots","Checkpoint retention","Maximum retained file snapshots (1–100).",Kind::Count),
    field(View::Advanced,"clock_tools","System clock","Allow Mercury to request the local time tool.",Kind::Check),
    field(View::Advanced,"file_tools","File tools","Allow Mercury to request directory listing, search, read and write tools.",Kind::Check),
    field(View::Advanced,"skill_tools","Skills","Allow Mercury to discover and read workspace skills.",Kind::Check),
    field(View::Advanced,"memory_tool","Memory tools","Allow Mercury to call the selected provider’s memory tools.",Kind::Check),
    field(View::Advanced,"mcp_tools","MCP tools","Connect to the configured MCP server and offer its tools to Mercury.",Kind::Check),
    field(View::Advanced,"plugin_auto_update","Update plugins automatically","Each time Mercury starts and once a day, refresh the plugin catalog, show newly published plugins and move installed plugins to the newest versions in the catalog. Plugins you switched off stay off.",Kind::Check),
    field(View::Advanced,"max_turns","Maximum iterations","Maximum tool-call rounds per agent turn.",Kind::Count),
    field(View::Advanced,"prompt_cache_ttl","Prompt cache lifetime","auto, 5m or 1h. Auto keeps routines on 5 minutes and moves a chat to 1 hour after its first pause longer than 5 minutes.",Kind::Text),
    field(View::Advanced,"tool_output_bytes","Maximum output bytes","Size limit for each tool result.",Kind::Count),
    field(View::Advanced,"tool_output_lines","Maximum output lines","Line limit for tool output.",Kind::Count),
    field(View::Advanced,"tool_output_line_length","Maximum line length","Character limit for each line of tool output.",Kind::Count),
    #[cfg(target_os="macos")]
    field(View::Advanced,"keep_awake","Keep computer awake","Prevent idle system sleep while Mercury is open.",Kind::Check),
    field(View::Sessions,"auto_archive","Auto-archive inactive sessions","Automatically archive inactive sessions. Pinned chats stay in your session list.",Kind::Check),
    field(View::Sessions,"auto_archive_days","Days of inactivity","How long to wait before archiving an inactive chat.",Kind::Count),
];
#[derive(Clone,Debug)]
pub(super) enum Action {
    Approval(&'static str),
    SetMemoryProviderId(String),
    MemoryProvidersLoaded(PathBuf, Result<serde_json::Value, String>),
    MemoryProviderSet(PathBuf, Result<serde_json::Value, String>),
    #[cfg(feature = "reliquary")]
    SwitchboardEndpoint(ModelSlot, String),
    #[cfg(feature = "reliquary")]
    SwitchboardModel(ModelSlot, String),
    #[cfg(feature = "reliquary")]
    SwitchboardReasoning(ModelSlot, String),
    #[cfg(feature = "reliquary")]
    SwitchboardDimensions(String),
    #[cfg(feature = "reliquary")]
    SwitchboardNormalization(String),
    #[cfg(feature = "reliquary")]
    SaveSwitchboard,
    #[cfg(feature = "reliquary")]
    SetPhyPerceptionEnabled(bool),
    #[cfg(feature = "reliquary")]
    SetEgoEnabled(bool),
    Set(&'static str,String,View), Edit(&'static str,String),Apply(View),Browse,DirectoryChosen(Result<Option<PathBuf>,String>),
    Restore(String),RestoreDone(String,Result<serde_json::Value,String>),Delete(String),DeleteDone(String,Result<serde_json::Value,String>),CancelDelete,ConfirmDelete,Maintain,MaintainDone(Result<serde_json::Value,String>),
}
#[derive(Default)]
pub(super) struct State {
    pub saved:ProfileSettings,
    /// Another agent's settings, edited from this window: its keep-awake belongs to its own window.
    passive:bool,
    #[cfg(feature = "reliquary")]
    switchboard: Option<HostedSwitchboardConfig>,
    #[cfg(feature = "reliquary")]
    switchboard_edits: Vec<(ModelSlot, Option<HostedModelRoute>)>,
    #[cfg(feature = "reliquary")]
    switchboard_dimensions: String,
    #[cfg(feature = "reliquary")]
    switchboard_normalization: String,
    #[cfg(feature = "reliquary")]
    switchboard_embedding_dirty: bool,
    edits:BTreeMap<&'static str,String>,
    pub archive:Vec<SessionSummary>,
    pub feedback:Option<Result<String,String>>,
    memory_inventory: Option<serde_json::Value>,
    delete:Option<String>,
    awake:Option<Child>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct Choice(&'static str, &'static str);
impl Choice {
    fn selected(options: &[Self], id: &str) -> Option<Self> {
        options.iter().find(|choice| choice.0 == id).copied()
    }
}
impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(tr(self.1)) }
}
#[derive(Clone, PartialEq, Eq)]
struct MemoryChoice { id:String, label:String }
impl std::fmt::Display for MemoryChoice { fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str(&self.label) } }

pub(super) fn load_memory_providers(app:&mut Mercury)->Task<Message>{
    let Some(root) = app.library.as_ref().map(|library| library.root().to_owned()) else {
        return Task::none();
    };
    if super::profiles::owner_active(app) {
        let config=app.config.clone(); let request_root=root.clone();
        return Task::perform(super::local_gateway::catalog_request(request_root,config,"memory.providers",serde_json::json!({})),
            move |result| Message::ProfileSetting(Action::MemoryProvidersLoaded(root.clone(), result)));
    }
    let Ok(conn)=app.chat_connection() else{return Task::none()};
    Task::perform(
        async move { conn.request("memory.providers", serde_json::json!({})).await },
        move |result| Message::ProfileSetting(Action::MemoryProvidersLoaded(root.clone(), result)),
    )
}
impl Drop for State{fn drop(&mut self){self.release_awake();}}
impl State {
    fn release_awake(&mut self){if let Some(mut child)=self.awake.take(){let _=child.kill();let _=child.wait();}}
    fn sync_awake(&mut self)->Result<(),String>{
        if self.passive {return Ok(());}
        #[cfg(target_os="macos")]
        if self.saved.keep_awake && self.awake.is_none(){
            self.awake=Some(Command::new("/usr/bin/caffeinate").args(["-i","-w",&std::process::id().to_string()]).spawn().map_err(|e|e.to_string())?);return Ok(());
        }
        if !self.saved.keep_awake {self.release_awake();}
        Ok(())
    }
    /// Another agent's settings, read from its folder for its agent page.
    pub fn load_for_agent(root:&Path)->Self{Self::load_with(root,true)}
    pub fn load(root:&Path)->Self{Self::load_with(root,false)}
    fn load_with(root:&Path,passive:bool)->Self{
        let mut state=Self::default(); state.passive=passive;
        match ProfileSettings::load(root) {
            Ok(saved)=>{
                state.saved=saved;
            }
            Err(e)=>state.feedback=Some(Err(e.to_string())),
        }
        #[cfg(feature = "reliquary")]
        {
            match mercury_reliquary_plugin::switchboard_config(root) {
                Ok(config) => state.switchboard = Some(config),
                Err(error) => state.feedback=Some(Err(crate::tr_format!("Could not load Reliquary Switchboard settings: {error:#}", "无法加载 Reliquary Switchboard 设置：{error:#}", "無法載入 Reliquary Switchboard 設定：{error:#}"))),
            }
            state.sync_switchboard_embedding();
        }
        if let Err(e)=state.sync_awake(){state.feedback=Some(Err(e));}
        state
    }
    #[cfg(feature = "reliquary")]
    fn sync_switchboard_embedding(&mut self) {
        let embedding = self.switchboard.as_ref()
            .and_then(|config| config.model(ModelSlot::Embedding))
            .and_then(|route| route.embedding.as_ref());
        self.switchboard_dimensions = embedding
            .map(|settings| settings.dimensions.to_string())
            .unwrap_or_default();
        self.switchboard_normalization = match embedding.map(|settings| settings.normalization) {
            Some(EmbeddingNormalization::L2) => "L2",
            _ => "None",
        }.into();
        self.switchboard_embedding_dirty = false;
    }

    pub fn archived(&mut self,lib:&Library){
        match lib.list_sessions(&SessionQuery{archive:ArchiveFilter::Archived,..Default::default()}){
            Ok(archive)=>self.archive=archive,Err(e)=>self.feedback=Some(Err(e.to_string())),
        }
    }
    fn value(&self,f:&Field)->String{
        if let Some(v)=self.edits.get(f.key){return v.clone();}
        let v=serde_json::to_value(&self.saved).unwrap_or_default();
        match &v[f.key] {serde_json::Value::Null=>String::new(),serde_json::Value::String(s)=>s.clone(),other=>other.to_string()}
    }
    fn apply(&mut self,page:View,root:&Path)->Result<(),String>{
        let mut changes=serde_json::Map::new();
        for f in FIELDS.iter().filter(|f|f.page==page){
            let Some(entry)=self.edits.get(f.key) else{continue;};
            let entry=entry.trim();
            changes.insert(f.key.to_string(),match f.kind {
                Kind::Count=>serde_json::json!(entry.parse::<u64>().map_err(|_|crate::tr_format!("Enter a whole number for {}.", "请为“{}”输入整数。", "請為「{}」輸入整數。",tr(f.label)))?),
                Kind::Check=>serde_json::json!(entry.parse::<bool>().map_err(|_|tr("Invalid setting"))?),
                Kind::Directory if entry.is_empty()=>serde_json::Value::Null,
                Kind::Directory=>{let path=super::expand_path(entry).canonicalize().map_err(|_|tr("Choose an existing project folder"))?;
                    if !path.is_dir(){return Err(tr("Choose a project folder").into())}serde_json::json!(path)}
                _=>serde_json::json!(entry),
            });
        }
        let next=ProfileSettings::update(root,&changes).map_err(|e|format!("{e:#}"))?;
        self.saved=next;self.edits.retain(|k,_|!FIELDS.iter().any(|f|f.key==*k && f.page==page));
        self.sync_awake()
    }
}
#[cfg(feature = "reliquary")]
fn switchboard_route(state: &State, slot: ModelSlot) -> Option<&HostedModelRoute> {
    let pending = state.switchboard_edits.iter().rev().find(|(edited,_)|*edited==slot)
        .map(|(_,route)|route.as_ref());
    effective_route(pending,state.switchboard.as_ref().and_then(|config|config.model(slot)))
}
#[cfg(any(feature = "reliquary", test))]
fn effective_route<'a, T>(pending: Option<Option<&'a T>>, saved: Option<&'a T>) -> Option<&'a T> {
    match pending { Some(route) => route, None => saved }
}
#[cfg(feature = "reliquary")]
fn route_for_edit(state: &State, slot: ModelSlot) -> Option<HostedModelRoute> {
    switchboard_route(state,slot).cloned()
}
#[cfg(feature = "reliquary")]
fn switchboard_edit(state: &mut State, slot: ModelSlot, route: Option<HostedModelRoute>) {
    if let Some((_,existing))=state.switchboard_edits.iter_mut().find(|(edited,_)|*edited==slot) {
        *existing=route;
    } else { state.switchboard_edits.push((slot,route)); }
    state.feedback=None;
}
#[cfg(feature = "reliquary")]
fn nonempty(value: String) -> Option<String> {
    let value=value.trim().to_owned(); (!value.is_empty()).then_some(value)
}
pub(super) fn update(app:&mut Mercury,action:Action)->Task<Message>{
    match action {
        Action::SetMemoryProviderId(id) => return set_memory_provider(app,id),
        action => return update_other(app,action),
    }
}
fn set_memory_provider(app:&mut Mercury,id:String)->Task<Message>{
    let Some(root) = app.library.as_ref().map(|library| library.root().to_owned()) else {
        return Task::none();
    };
    if super::profiles::owner_active(app) {
        let config=app.config.clone(); let request_root=root.clone();
        return Task::perform(super::local_gateway::catalog_request(request_root,config,"memory.provider.set",serde_json::json!({"provider":id})),
            move |result| Message::ProfileSetting(Action::MemoryProviderSet(root.clone(), result)));
    }
    let Ok(conn)=app.chat_connection() else {app.profile_settings.feedback=Some(Err(tr("The profile gateway is unavailable.").into()));return Task::none()};
    Task::perform(
        async move { conn.request("memory.provider.set", serde_json::json!({"provider":id})).await },
        move |result| Message::ProfileSetting(Action::MemoryProviderSet(root.clone(), result)),
    )
}
/// The settings the page shows: the viewed agent's on its agent page, else this window's.
fn settings(app:&Mercury)->&State{ super::profiles::owner_settings(app).unwrap_or(&app.profile_settings) }

fn update_other(app:&mut Mercury,action:Action)->Task<Message>{
    let Some(lib)=app.library.clone() else{return Task::none()};
    let state=&mut app.profile_settings;
    match action {
        Action::Approval(mode) => {
            let changes = serde_json::Map::from_iter([("approval_mode".to_owned(), serde_json::json!(mode))]);
            match ProfileSettings::update(lib.root(), &changes) {
                Ok(saved) => {
                    state.saved = saved;
                    state.feedback = Some(Ok(tr("Approval mode saved.").into()));
                    if !super::profiles::owner_active(app) && !app.chat.is_remote() {
                        return app.refresh_approval(true);
                    }
                }
                Err(error) => {
                    state.feedback = Some(Err(format!("{error:#}")));
                    app.error(tr("Could not save the approval mode."));
                }
            }
        }
        Action::MemoryProvidersLoaded(root, result) if root == lib.root() => {
            match result {
                Ok(value) => {
                    if let Some(id) = value["selected"].as_str()
                        && let Ok(provider) = MemoryProvider::from_id(id)
                    {
                        state.saved.memory_provider = provider;
                    }
                    state.memory_inventory = Some(value);
                }
                Err(error) => state.feedback = Some(Err(error)),
            }
        }
        Action::MemoryProviderSet(root, result) if root == lib.root() => {
            match result {
                Ok(value) => {
                    if let Some(id) = value["selected"].as_str()
                        && let Ok(provider) = MemoryProvider::from_id(id)
                    {
                        state.saved.memory_provider = provider;
                    }
                    state.memory_inventory = Some(value);
                    state.feedback = Some(Ok(tr("Memory provider saved.").into()));
                }
                Err(error) => state.feedback = Some(Err(error)),
            }
        }
        Action::MemoryProvidersLoaded(..) | Action::MemoryProviderSet(..) => {}
        Action::SetMemoryProviderId(_) => unreachable!(),
        #[cfg(feature = "reliquary")]
        Action::SwitchboardEndpoint(slot, endpoint) => {
            let route = if endpoint.is_empty() {
                None
            } else {
                let (model, reasoning_effort, embedding) = route_for_edit(state, slot)
                    .map(|route| (route.model, route.reasoning_effort, route.embedding))
                    .unwrap_or_default();
                Some(HostedModelRoute { endpoint, model, reasoning_effort, embedding })
            };
            switchboard_edit(state, slot, route);
        }
        #[cfg(feature = "reliquary")]
        Action::SwitchboardModel(slot, model) => {
            if let Some(mut route) = route_for_edit(state, slot) {
                route.model = nonempty(model);
                switchboard_edit(state, slot, Some(route));
            }
        }
        #[cfg(feature = "reliquary")]
        Action::SwitchboardReasoning(slot, effort) => {
            if let Some(mut route) = route_for_edit(state, slot) {
                route.reasoning_effort = (effort != "Default").then_some(effort);
                switchboard_edit(state, slot, Some(route));
            }
        }
        #[cfg(feature = "reliquary")]
        Action::SwitchboardDimensions(value) => {
            state.switchboard_dimensions = value;
            state.switchboard_embedding_dirty = true;
            state.feedback = None;
        }
        #[cfg(feature = "reliquary")]
        Action::SwitchboardNormalization(value) => {
            state.switchboard_normalization = value;
            state.switchboard_embedding_dirty = true;
            state.feedback = None;
        }
        #[cfg(feature = "reliquary")]
        Action::SaveSwitchboard => {
            let result = (|| -> anyhow::Result<_> {
                let slot = ModelSlot::Embedding;
                let route_edited = state.switchboard_edits.iter().any(|(edited, _)| *edited == slot);
                let mut embedding_applied = false;
                if let Some(mut route) = route_for_edit(state, slot)
                    && (route_edited || state.switchboard_embedding_dirty)
                {
                    let dimensions = state.switchboard_dimensions.trim().parse::<u32>()
                        .ok().filter(|value| *value > 0)
                        .ok_or_else(|| anyhow::anyhow!(tr("Enter the embedding model’s positive output dimension.")))?;
                    let normalization = match state.switchboard_normalization.as_str() {
                        "L2" => EmbeddingNormalization::L2,
                        _ => EmbeddingNormalization::None,
                    };
                    route.embedding = Some(HostedEmbeddingSettings { dimensions, normalization });
                    switchboard_edit(state, slot, Some(route));
                    embedding_applied = true;
                }
                let saved = mercury_reliquary_plugin::save_switchboard_config(
                    lib.root(), &state.switchboard_edits,
                )?;
                Ok((saved, embedding_applied))
            })();
            let decision_edited = state.switchboard_edits.iter()
                .any(|(slot, _)| *slot == ModelSlot::GeneralDecision);
            let reload = result.as_ref().is_ok_and(|(saved, _)| {
                state.saved.memory_ego_enabled || decision_edited
                    || saved.model(ModelSlot::GeneralDecision).is_some()
            });
            state.feedback = Some(match result {
                Ok((saved, embedding_applied)) => {
                    state.switchboard_edits.clear();
                    state.switchboard = Some(saved);
                    if !state.switchboard_embedding_dirty || embedding_applied {
                        state.sync_switchboard_embedding();
                    }
                    Ok(tr("Reliquary Switchboard settings saved.").into())
                }
                Err(error) => Err(format!("{error:#}")),
            });
            if reload {
                return app.sync_workspace_memory(lib.root().to_owned());
            }
        }
        #[cfg(feature = "reliquary")]
        Action::SetPhyPerceptionEnabled(enabled) => {
            let changes = serde_json::Map::from_iter([(
                "memory_phy_perception_enabled".to_owned(),
                serde_json::json!(enabled),
            )]);
            match ProfileSettings::update(lib.root(), &changes) {
                Ok(saved) => {
                    state.saved = saved;
                    state.feedback = Some(Ok(tr("Private PHY Perception settings saved.").into()));
                    return app.sync_workspace_memory(lib.root().to_owned());
                }
                Err(error) => state.feedback = Some(Err(format!("{error:#}"))),
            }
        }
        #[cfg(feature = "reliquary")]
        Action::SetEgoEnabled(enabled) => {
            let changes = serde_json::Map::from_iter([(
                "memory_ego_enabled".to_owned(),
                serde_json::json!(enabled),
            )]);
            match ProfileSettings::update(lib.root(), &changes) {
                Ok(saved) => {
                    state.saved = saved;
                    state.feedback = Some(Ok(tr("Reliquary Ego settings saved.").into()));
                    return app.sync_workspace_memory(lib.root().to_owned());
                }
                Err(error) => state.feedback = Some(Err(format!("{error:#}"))),
            }
        }
        // Switches and pickers save on change, as the original's autosave does.
        Action::Set(key,value,page)=>{state.edits.insert(key,value);return update(app,Action::Apply(page));}
        Action::Edit(key,value)=>{state.edits.insert(key,value);state.feedback=None;}
        Action::Apply(page)=>{
            let result=state.apply(page,lib.root());let applied=result.is_ok();state.feedback=Some(result.map(|_|tr("Settings saved").into()));
            if applied && page==View::Sessions{return update(app,Action::Maintain)}
        }
        Action::Browse=>return Task::perform(async {tokio::task::spawn_blocking(|| super::choose_folder(super::picker::choose)).await.map_err(|e|e.to_string()).and_then(|r|r)},|r|Message::ProfileSetting(Action::DirectoryChosen(r))),
        Action::DirectoryChosen(Ok(Some(folder)))=>return update(app,Action::Edit("default_directory",folder.display().to_string())),
        Action::DirectoryChosen(Err(e))=>state.feedback=Some(Err(e)),
        Action::DirectoryChosen(Ok(None))=>{}
        Action::Maintain=>{
            if state.saved.auto_archive {
                let profile_root=lib.root().to_path_buf();
                let provider=app.config.clone();
                let days=state.saved.auto_archive_days;
                let current_session_id=app.current.as_ref().map(|s|s.id.clone());
                return Task::perform(async move {
                    super::local_gateway::catalog_request(
                        profile_root,provider,"catalog.archive_inactive",
                        serde_json::json!({"days":days,"current_session_id":current_session_id}),
                    ).await
                },|result|Message::ProfileSetting(Action::MaintainDone(result)));
            }
            if app.settings_view==View::Sessions{state.archived(&lib);}
            app.refresh_sessions();
        }
        Action::MaintainDone(result)=>{
            if let Err(error)=result{state.feedback=Some(Err(error));}
            if app.settings_view==View::Sessions{state.archived(&lib);}
            app.refresh_sessions();
        }
        Action::Restore(id)=>{
            if lib.session(&id).is_ok_and(|summary|summary.source==SessionSource::Native) {
                let profile_root=lib.root().to_path_buf();
                let provider=app.config.clone();
                let message_id=id.clone();
                return Task::perform(async move {
                    super::local_gateway::catalog_request(
                        profile_root,provider,"catalog.session.set",
                        serde_json::json!({"session_id":id,"archived":false}),
                    ).await
                },move|result|Message::ProfileSetting(Action::RestoreDone(message_id,result)));
            }
            state.feedback=Some(lib.set_archived(&id,false).map(|_|tr("Session restored").into()).map_err(|e|e.to_string()));
            state.archived(&lib);app.refresh_sessions();
        }
        Action::RestoreDone(id,result)=>{
            let succeeded=result.is_ok();
            state.feedback=Some(result.map(|_|tr("Session restored").into()));
            if succeeded && let Ok(summary)=lib.session(&id)
                && app.current.as_ref().is_some_and(|current|current.id==id) { app.current=Some(summary); }
            state.archived(&lib);app.refresh_sessions();
        }
        Action::Delete(id)=>state.delete=Some(id),
        Action::CancelDelete=>state.delete=None,
        Action::ConfirmDelete=>if let Some(id)=state.delete.take(){
            if lib.session(&id).is_ok_and(|summary|summary.source==SessionSource::Native) {
                let profile_root=lib.root().to_path_buf();
                let provider=app.config.clone();
                let message_id=id.clone();
                return Task::perform(async move {
                    super::local_gateway::catalog_request(
                        profile_root,provider,"catalog.session.delete",
                        serde_json::json!({"session_id":id}),
                    ).await
                },move|result|Message::ProfileSetting(Action::DeleteDone(message_id,result)));
            }
            state.feedback=Some(lib.delete_archived(&id).map_err(|e|e.to_string()).map(|()|{
                let pending=lib.pending_memory_deletions().is_ok_and(|pending|pending.contains(&id));
                deleted_message(pending).into()
            }));
            state.archived(&lib);app.refresh_sessions();
        },
        Action::DeleteDone(_id,result)=>{
            state.feedback=Some(result.map(|reply|deleted_message(reply["memory_synced"]==false).into()));
            state.archived(&lib);app.refresh_sessions();
        }
    }
    Task::none()
}

fn deleted_message(cleanup_pending:bool)->&'static str {
    if cleanup_pending {tr("Chat deleted. Reliquary cleanup pending.")} else {tr("Session deleted")}
}

#[cfg(feature = "reliquary")]
#[derive(Clone, PartialEq)]
struct SwitchboardEndpointChoice { value: String, label: String }
#[cfg(feature = "reliquary")]
impl std::fmt::Display for SwitchboardEndpointChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.label) }
}
#[cfg(feature = "reliquary")]
fn slot_name(slot: ModelSlot) -> &'static str {
    match slot {
        ModelSlot::General => tr("General"),
        ModelSlot::Insomnia => "Insomnia",
        ModelSlot::InsomniaMetadata => tr("Insomnia metadata"),
        ModelSlot::EntityExtraction => tr("Entity extraction"),
        ModelSlot::GeneralDecision => tr("General decision"),
        ModelSlot::EntityResolutionDecision => tr("Entity resolution decision"),
        ModelSlot::MemoryRetrievalDecision => tr("Memory retrieval decision"),
        ModelSlot::MemoryContext => tr("Memory Context"),
        ModelSlot::EntityResolution => tr("Entity resolution"),
        ModelSlot::Dream => "Dream",
        ModelSlot::Embedding => tr("Embeddings"),
    }
}
#[cfg(feature = "reliquary")]
fn switchboard_route_row(app: &Mercury, slot: ModelSlot) -> Element<'_, Message> {
    use mercury_engine::{accounts, inference::InferenceTarget};

    let current = switchboard_route(settings(app), slot);
    let endpoint = current.map(|route| route.endpoint.as_str()).unwrap_or("");
    let no_route_label = match slot {
        ModelSlot::Embedding => tr("No embedding route"),
        ModelSlot::GeneralDecision => tr("No decision route"),
        ModelSlot::General | ModelSlot::EntityExtraction | ModelSlot::EntityResolution => tr("No route configured"),
        _ => tr("Use fallback"),
    };
    let mut options = vec![SwitchboardEndpointChoice {
        value: String::new(),
        label: no_route_label.into(),
    }];
    if slot != ModelSlot::Embedding {
        options.extend([
            SwitchboardEndpointChoice {
                value: InferenceTarget::Chat.key(),
                label: tr("Current chat").into(),
            },
            SwitchboardEndpointChoice {
                value: InferenceTarget::Account("nous".into()).key(),
                label: tr("Nous Portal account").into(),
            },
        ]);
        options.extend(accounts::CATALOG.iter().filter_map(|account| {
            let value = InferenceTarget::Account(account.id.into()).key();
            InferenceTarget::parse(&value).ok().map(|_| SwitchboardEndpointChoice {
                value,
                label: tr(account.name).into(),
            })
        }));
    }
    options.extend(app.models.endpoints.iter().map(|saved| SwitchboardEndpointChoice {
        value: InferenceTarget::Endpoint(saved.id.clone()).key(),
        label: saved.name.clone(),
    }));
    if !endpoint.is_empty() && !options.iter().any(|choice| choice.value == endpoint) {
        options.push(SwitchboardEndpointChoice {
            value: endpoint.into(),
            label: tr("Unavailable route").into(),
        });
    }
    let selected = options.iter().find(|choice| choice.value == endpoint).cloned();
    let picker = pick_list(options, selected, move |choice| {
        Message::ProfileSetting(Action::SwitchboardEndpoint(slot, choice.value))
    }).text_size(11).width(165);
    let mut controls = row![picker].spacing(5).align_y(Alignment::Center);
    if let Some(route) = current {
        let model = text_input(tr("Model override (optional)"), route.model.as_deref().unwrap_or(""))
            .size(11)
            .padding([5, 7])
            .width(165)
            .on_input(move |value| Message::ProfileSetting(Action::SwitchboardModel(slot, value)));
        controls = controls.push(model);
        if slot != ModelSlot::Embedding && !slot.is_decision() {
            let choices = ["Default", "none", "minimal", "low", "medium", "high", "xhigh", "max"].map(|id| Choice(id, id));
            let selected = Choice::selected(&choices, route.reasoning_effort.as_deref().unwrap_or("Default"));
            let reasoning = pick_list(choices, selected, move |value| {
                Message::ProfileSetting(Action::SwitchboardReasoning(slot, value.0.into()))
            }).text_size(11).width(90);
            controls = controls.push(reasoning);
        }
    }
    let description = match slot {
        ModelSlot::General => tr("Default completion route for Reliquary. Initially uses the Mercury chat model."),
        ModelSlot::GeneralDecision => tr("Shared decision route. Perception requires this route for verification and review."),
        ModelSlot::EntityResolution => tr("Required for completed-turn processing. Initially uses the Mercury chat model."),
        ModelSlot::EntityExtraction => tr("Optional route for entity extraction."),
        ModelSlot::Embedding if app.models.endpoints.is_empty() => tr("Add a saved OpenAI-compatible endpoint under Models."),
        ModelSlot::Embedding => tr("Choose the endpoint used for indexing and recall."),
        _ => tr("Optional override. Reliquary applies its fallback when this slot is unset."),
    };
    if current.is_some() {
        super::settings::card_row_stacked(slot_name(slot), description, controls.into(), app.dark)
    } else {
        super::settings::card_row(slot_name(slot), description, controls.into(), app.dark)
    }
}

#[cfg(feature = "reliquary")]
fn switchboard_rows(app: &Mercury) -> Vec<Element<'_, Message>> {
    let mut rows = ModelSlot::ALL.into_iter()
        .map(|slot| switchboard_route_row(app, slot))
        .collect::<Vec<_>>();
    let state = settings(app);
    let dimensions = text_input(tr("Dimensions"), &state.switchboard_dimensions)
        .size(11)
        .padding([5, 7])
        .width(90)
        .on_input(|value| Message::ProfileSetting(Action::SwitchboardDimensions(value)));
    let normalization = if state.switchboard_normalization.is_empty() {
        "None".into()
    } else {
        state.switchboard_normalization.clone()
    };
    let options = [Choice("None", "None"), Choice("L2", "L2")];
    let selected = Choice::selected(&options, &normalization);
    let norm = pick_list(options, selected, |value| {
        Message::ProfileSetting(Action::SwitchboardNormalization(value.0.into()))
    }).text_size(11).width(90);
    let save = button(text(tr("Save Switchboard")).size(12))
        .on_press(Message::ProfileSetting(Action::SaveSwitchboard));
    let controls = row![dimensions, norm, save].spacing(6).align_y(Alignment::Center);
    rows.push(super::settings::card_row(
        tr("Embedding settings"),
        tr("Set the model’s output dimensions and normalization."),
        controls.into(),
        app.dark,
    ));
    rows.push(super::settings::card_row(
        tr("Private PHY Perception"),
        tr("Create and review Observations in this profile's active private PHY. Requires General decision in Switchboard."),
        super::settings::switch(
            state.saved.memory_phy_perception_enabled,
            |enabled| Message::ProfileSetting(Action::SetPhyPerceptionEnabled(enabled)),
            app.dark,
        ).into(),
        app.dark,
    ));
    rows
}

pub(super) fn view(app:&Mercury,page:View)->Element<'_,Message>{
    let p=ui::palette(app.dark);let state=settings(app);
    let title=match page {View::Chat=>tr("Behavior"),View::Workspace=>tr("Projects & files"),View::Memory=>tr("Persistent memory"),View::Safety=>tr("Approvals"),View::Advanced=>tr("Runtime & tool output"),View::Sessions=>tr("Sessions"),_=>""};
    let dark=app.dark;
    let mut body=column![super::settings::section_title(title,dark)].spacing(8);
    let mut rows=Vec::new();
    if page == View::Safety {
        let modes = super::statusbar::APPROVAL_MODES.map(|(id, label, _)| Choice(id, label));
        let selected = Choice::selected(&modes, &state.saved.approval_mode);
        let selector = pick_list(modes, selected,
            |mode| Message::ProfileSetting(Action::Approval(mode.0)))
            .width(165).text_size(13).padding([7, 10]);
        rows.push(super::settings::card_row(tr("Approval mode"), tr("Choose when this profile asks before running a tool."), selector.into(), dark));
    }
    if page == View::Memory {
        use MemoryProvider::{Auto, External, Notes, Off, Reliquary};
        let saved = &state.saved;
        let stock = mercury_gateway::stock_plugins::has_memory_plugin();
        let description = match &saved.memory_provider {
            Auto if stock => tr("Use Reliquary if this profile is already enrolled. Otherwise use its Markdown notes."),
            Auto => tr("Use this profile’s Markdown notes."),
            Reliquary if stock => tr("Enroll this profile with the Reliquary stock plugin. New chats can capture turns and query their assigned memory."),
            Reliquary => tr("This build does not include the Reliquary stock plugin."),
            Notes => tr("Store agent and user notes in this profile’s Markdown files."),
            External if !saved.external_memory_connector =>
                tr("In Capabilities > Connectors, configure your MCP server and select \"Use as external memory provider\"."),
            External if !saved.mcp_tools || !saved.memory_tool =>
                tr("Enable both MCP tools and Memory tools in Advanced to use the external provider."),
            External => tr("Use tools from the MCP server designated for memory in Capabilities > Connectors."),
            Off => tr("Turn off persistent memory for this profile."),
            MemoryProvider::Plugin(_) => tr("Use the selected installed Python memory provider."),
        };
        let saved_id=saved.memory_provider.as_id().to_string();
        let selected_id = state.memory_inventory.as_ref().and_then(|v|v["selected"].as_str()).unwrap_or(&saved_id);
        let mut options:Vec<MemoryChoice> = if let Some(providers)=state.memory_inventory.as_ref().and_then(|v|v["providers"].as_array()) {
            providers.iter().filter_map(|provider| {
                let id=provider["id"].as_str()?;
                let label=provider["label"].as_str().unwrap_or(id);
                Some(MemoryChoice{id:id.to_owned(),label:if provider["status"]=="unavailable" {crate::tr_format!("{label} (unavailable)", "{label}（不可用）", "{label}（無法使用）")} else {label.to_owned()}})
            }).collect()
        } else {
            let mut builtins=vec![Auto,Notes,External,Off];if stock||saved.memory_provider==Reliquary{builtins.insert(1,Reliquary)}
            builtins.into_iter().map(|p| {
                let id = p.as_id().into_owned();
                MemoryChoice { label: tr(&id).to_owned(), id }
            }).collect()
        };
        if !options.iter().any(|option|option.id==selected_id) {options.push(MemoryChoice{id:selected_id.to_owned(),label:selected_id.to_owned()});}
        let selected=options.iter().find(|option|option.id==selected_id).cloned();
        let selector = pick_list(options, selected,
            |choice| Message::ProfileSetting(Action::SetMemoryProviderId(choice.id)))
            .width(165).text_size(13).padding([7, 10]);
        rows.push(super::settings::card_row(tr("Memory provider"), description, selector.into(), dark));
        if let Some(reason)=state.memory_inventory.as_ref().and_then(|v|v["providers"].as_array()).into_iter().flatten().find(|provider|provider["id"]==selected_id).and_then(|provider|provider["reason"].as_str()) {
            rows.push(super::settings::card_row(tr("Provider status"), reason, Space::new().into(), dark));
        }
        if stock && matches!(saved.memory_provider, Reliquary | Auto) {
            #[cfg(feature = "reliquary")] {
                rows.push(super::settings::card_row(
                    "Reliquary Ego",
                    tr("Use approved Identity, Pins and verified summaries. Enable writes to this profile's active private PHY."),
                    super::settings::switch(saved.memory_ego_enabled,
                        |enabled| Message::ProfileSetting(Action::SetEgoEnabled(enabled)), dark).into(),
                    dark,
                ));
                rows.extend(switchboard_rows(app));
            }
        }
    }
    for f in FIELDS.iter().filter(|f|f.page==page){
        if page == View::Memory && !matches!(state.saved.memory_provider, MemoryProvider::Auto | MemoryProvider::Notes) {
            continue;
        }
        let key=f.key;let value=state.value(f);
        let control:Element<'_,Message>=match f.kind {
            Kind::Check=>super::settings::switch(value=="true",move|b|Message::ProfileSetting(Action::Set(key,b.to_string(),page)),dark),
            Kind::Personality=>{
                let options=std::iter::once("default".to_owned()).chain(PERSONALITIES.keys().cloned()).collect::<Vec<_>>();
                pick_list(options,Some(value),move|s|Message::ProfileSetting(Action::Set(key,s,page))).width(180).text_size(13).padding([7,10]).into()
            }
            _=>{
                let input=text_input(if key=="timezone"{tr("System default")}else{""},&value).size(13).padding([7,10]).width(if f.kind==Kind::Count{110}else{220})
                .style(super::settings::field_style(dark))
                .on_input(move|s|Message::ProfileSetting(Action::Edit(key,s))).on_submit(Message::ProfileSetting(Action::Apply(page)));
                if f.kind==Kind::Directory {row![input,button(text(tr("Browse…")).size(13)).padding([7,10]).on_press(Message::ProfileSetting(Action::Browse))].spacing(6).into()}else{input.into()}
            }
        };
        rows.push(super::settings::card_row(tr(f.label),tr(f.description),control,dark));
    }
    body=body.push(super::settings::card(rows,dark));
    // Text fields save on Enter; Apply is offered only while one has unsaved edits.
    let dirty=FIELDS.iter().any(|f|f.page==page && matches!(f.kind,Kind::Count|Kind::Text|Kind::Directory) && state.edits.contains_key(f.key));
    if dirty {body=body.push(row![text(tr("Unsaved changes")).size(12).color(p.muted),Space::new().width(Fill),button(text(tr("Save")).size(13)).padding([6,14]).on_press(Message::ProfileSetting(Action::Apply(page)))].align_y(Alignment::Center));}
    if let Some(result)=&state.feedback{body=body.push(match result {Ok(s)=>text(s).color(p.muted),Err(s)=>text(s).color(iced::Color::from_rgb8(194,61,64))}.size(12));}
    if page==View::Workspace {body=body.push(Space::new().height(12)).push(super::project_discovery::view(app));}
    if page==View::Safety {body=body.push(super::checkpoint_ui::view(app));}
    if page==View::Sessions{
        body=body.push(text(tr("Archived sessions")).size(16));
        if state.archive.is_empty(){body=body.push(text(tr("No archived sessions")).size(13).color(p.muted));}
        for chat in &state.archive{
            let (restore,remove)=(chat.id.clone(),chat.id.clone());
            body=body.push(row![text(&chat.title).size(13).width(Fill),
                button(text(tr("Restore")).size(12)).on_press(Message::ProfileSetting(Action::Restore(restore))),
                button(text(tr("Delete…")).size(12)).on_press(Message::ProfileSetting(Action::Delete(remove)))].spacing(6));
            if state.delete.as_ref()==Some(&chat.id) {
                body=body.push(row![text(tr("Permanently delete this archived conversation?")).size(12),
                button(text(tr("Cancel")).size(12)).on_press(Message::ProfileSetting(Action::CancelDelete)),
                button(text(tr("Delete permanently")).size(12)).on_press(Message::ProfileSetting(Action::ConfirmDelete))].spacing(6));
            }
        }
        body=body.push(button(text(tr("Import sessions…")).size(13)).on_press(Message::Navigate(super::Screen::Import)));
    }
    super::settings::settings_content(container(body).width(Fill).into())
}

#[test]
fn selected_workspace_stages_the_default_directory() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = update(&mut app, Action::DirectoryChosen(Ok(Some("work space".into()))));
        assert_eq!(app.profile_settings.edits["default_directory"], "work space");
    });
}

#[cfg(test)]
mod switchboard_tests {
    use super::effective_route;

    #[test]
    fn profile_choices_select_by_id_and_display_the_active_language() {
        use super::Choice;
        use crate::i18n::{Language, activate};

        let modes = crate::statusbar::APPROVAL_MODES.map(|(id, label, _)| Choice(id, label));
        let selected = Choice::selected(&modes, "smart").unwrap();
        for (lang, label) in [(Language::Simplified, "智能"), (Language::Traditional, "智慧")] {
            activate(Some(lang));
            assert_eq!(selected.to_string(), label);
            assert_eq!(selected.0, "smart");
            assert!(Choice::selected(&modes, label).is_none());
        }
        activate(None);
        assert_eq!(selected.to_string(), "Smart");
    }

    #[cfg(feature = "reliquary")]
    #[test]
    fn switchboard_rows_explain_their_distinct_routing_requirements() {
        use super::{Mercury, ModelSlot, switchboard_route_row, switchboard_rows};
        use crate::i18n::{Language, activate};
        use crate::interaction_tests::{element_texts, isolated_ui_test};

        isolated_ui_test(|| {
            let (app, _boot) = Mercury::new();
            for (slot, explanation) in [
                (ModelSlot::General, "Default completion route for Reliquary"),
                (ModelSlot::GeneralDecision, "Perception requires this route for verification and review"),
                (ModelSlot::EntityResolution, "Required for completed-turn processing"),
            ] {
                let labels = element_texts(switchboard_route_row(&app, slot));
                assert!(labels.iter().any(|label| label.contains(explanation)), "{labels:?}");
            }
            for (language, expected) in [
                (Language::Simplified, ["通用决策", "嵌入设置", "保存 Switchboard", "私有 PHY 感知"]),
                (Language::Traditional, ["一般決策", "嵌入設定", "儲存 Switchboard", "私人 PHY 感知"]),
            ] {
                activate(Some(language));
                let rows = switchboard_rows(&app);
                assert_eq!(rows.len(), ModelSlot::ALL.len() + 2);
                let labels = element_texts(crate::settings::card(rows, app.dark));
                for title in expected {
                    assert!(labels.iter().any(|label| label == title), "missing {title}: {labels:?}");
                }
            }
            activate(None);
        });
    }

    #[test]
    fn staged_clear_hides_saved_route_and_staged_route_replaces_it() {
        let saved = String::from("saved");
        let pending = String::from("pending");
        assert!(effective_route(Some(None), Some(&saved)).is_none());
        assert_eq!(effective_route(None, Some(&saved)), Some(&saved));
        assert_eq!(effective_route(Some(Some(&pending)), Some(&saved)), Some(&pending));
    }
}
