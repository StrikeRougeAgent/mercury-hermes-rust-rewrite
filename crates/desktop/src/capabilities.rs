//! Capabilities page: port of app/capabilities (Skills · Plugins · Connectors · Tools).
//! The skills catalog is the published snapshot (`docs/api/skills.json`, ~104k rows),
//! decoded off the UI thread on first open. Installing, removing and switching a skill
//! writes the profile's skill library, which the agent reads on its next tool call.
use super::{Hermes, Message, ui};
use crate::appearance::text;
use hermes_engine::{connector, skill_catalog::{self, Entry}, tools, settings::ProfileSettings};
use iced::{Alignment, Border, Color, ContentFit, Element, Fill, Length, Task,
    widget::{Space, button, column, container, image, pick_list, row, rule, stack, text_input, toggler}};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::LazyLock};

mod review;

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Page { #[default] Skills, Plugins, Connectors, Toolsets }

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) enum Sort { #[default] Featured, Name, Installed }
impl std::fmt::Display for Sort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self { Sort::Featured => "Featured", Sort::Name => "Alphabetical", Sort::Installed => "Installed first" })
    }
}

#[derive(Clone)]
pub(super) enum Action {
    Show(Page), Search(String), Loaded(Result<usize, String>),
    Source(Facet), Category(Facet), InstalledOnly(bool), SortBy(Sort), ClearFilters, More,
    Hero(isize), Open(String), CloseDetail, Install(String), Installed(String, Result<skill_catalog::Status, String>),
    Enable(String, bool), Remove(String), EnableAll(bool),
    PluginCategory(Facet), Toolset(&'static str, bool),
    #[cfg(feature = "warlock")]
    WarlockEnable(bool),
    #[cfg(feature = "warlock")]
    WarlockUseMcp(bool),
    #[cfg(feature = "warlock")]
    WarlockBundle(String),
    #[cfg(feature = "warlock")]
    WarlockSaveBundle,
    #[cfg(feature = "warlock")]
    WarlockManual,
    /// Open the review of a catalog row before installing or updating it.
    PluginReview(String), PluginReviewCancel, PluginCheckCompatibility,
    PluginCompatibilityChecked(uuid::Uuid, Result<std::sync::Arc<hermes_engine::plugins::ReviewedCatalogPlugin>, String>),
    PluginConfirm(uuid::Uuid),
    PluginInstalled(String, Result<String, String>), PluginEnable(String, bool), PluginRemove(String), PluginsInstalledOnly(bool),
    PluginsCheck, PluginsChecked(Result<hermes_engine::plugins::updates::Status, String>),
    LaunchPluginsChecked(Result<hermes_engine::plugins::updates::Status, String>),
    PluginOpen(String), PluginClose, PluginField(String, String), PluginClearSecret(String), PluginSaveConfig, PluginSignIn(String), PluginSignedIn(String, Result<usize, String>),
    DiscoverSkills, SkillsReady(u64, Result<Value, String>), RuntimePlugins(Result<Value,String>),
    Url(String), Token(String), Save(bool), DiscoverTools, ToolsReady(u64, Result<Vec<String>, String>),
    Review(review::Action),
}

/// A filter value shown in a pick list; `None` is the "All …" row.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Facet { pub value: Option<String>, label: String }
impl std::fmt::Display for Facet { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.label) } }
fn all(label: &str) -> Facet { Facet { value: None, label: label.into() } }
fn facet(value: &str, count: usize) -> Facet { Facet { value: Some(value.into()), label: format!("{value} · {count}") } }

const PAGE: usize = 60;
const SHELF: usize = 6;

#[derive(Default)]
pub(super) struct State {
    page: Page, search: String, loaded: bool, loading: bool, error: Option<String>, notice: Option<String>,
    source: Option<String>, category: Option<String>, installed_only: bool, sort: Sort, limit: usize, hero: usize,
    status: skill_catalog::Status, installing: BTreeSet<String>, detail: Option<String>, document: Option<String>,
    sources: Vec<Facet>, categories: Vec<Facet>, plugin_category: Option<String>,
    plugins_installed: Vec<hermes_engine::plugins::Installed>, plugin_catalog: Vec<Plugin>, plugin_updates: hermes_engine::plugins::updates::Status, plugin_checking: bool, plugin_busy: BTreeSet<String>, plugins_installed_only: bool, plugin_pages: Vec<super::plugin_pages::Page>,
    plugin_detail: Option<String>,
    plugin_review: Option<PluginReview>,
    plugin_form: std::collections::BTreeMap<String, String>, plugin_clear_secrets: BTreeSet<String>, gateway_plugins: Vec<Value>,
    review: review::State,
    #[cfg(feature = "warlock")]
    warlock_bundle: String,
    #[cfg(feature = "warlock")]
    warlock_manual: bool,
    local: Vec<Value>, url: String, saved_url: String, token: String, has_token: bool, environment: bool, tools: Vec<String>, busy: bool, revision: u64,
}

// ---------------------------------------------------------------- plugins snapshot
/// A catalog row: the bundled catalog, or the newer one fetched at launch or by the daily update.
type Plugin = hermes_engine::plugins::updates::Row;

// ---------------------------------------------------------------- artwork
const ART_ONE: &[u8] = include_bytes!("../assets/catalog/official-art-card-one.jpg");
const ART_FEATURE: &[u8] = include_bytes!("../assets/catalog/official-art-feature.jpg");
const ART_MAIN: &[u8] = include_bytes!("../assets/catalog/official-art.jpg");
const ART_TWO: &[u8] = include_bytes!("../assets/catalog/official-art-card-two.jpg");
/// `catalog-curation.json` artwork, keyed by `category/name` of the built-in skill.
fn artwork(entry: &Entry) -> Option<image::Handle> {
    // Pre-cropped to the banner's aspect: the renderer does not clip an
    // overflowing `ContentFit::Cover` image to its container.
    static HANDLES: LazyLock<[image::Handle; 4]> = LazyLock::new(|| [ART_ONE, ART_FEATURE, ART_MAIN, ART_TWO].map(|bytes| crop(bytes, HERO_ASPECT)));
    let key = entry.id.strip_prefix("NousResearch/hermes-agent/skills/")?;
    Some(HANDLES[match key {
        "autonomous-ai-agents/hermes-agent" => 0, "autonomous-ai-agents/computer-use" => 1,
        "autonomous-ai-agents/codex" => 2, "autonomous-ai-agents/claude-code" => 3, _ => return None,
    }].clone())
}

const HERO_ASPECT: f32 = 3.6;
fn crop(bytes: &'static [u8], aspect: f32) -> image::Handle {
    let Ok(decoded) = ::image::load_from_memory(bytes) else { return image::Handle::from_bytes(bytes) };
    let (w, h) = (decoded.width(), decoded.height());
    let (cw, ch) = if w as f32 / h as f32 > aspect { ((h as f32 * aspect) as u32, h) } else { (w, (w as f32 / aspect) as u32) };
    let rgba = decoded.crop_imm((w - cw) / 2, (h - ch) / 2, cw, ch).to_rgba8();
    image::Handle::from_rgba(cw, ch, rgba.into_raw())
}

// ---------------------------------------------------------------- update
pub(super) fn open(app: &mut Hermes) -> Task<Message> {
    let root = app.library.as_ref().map(|lib| lib.root().to_owned());
    let state = &mut app.capabilities;
    state.detail = None; state.document = None; state.error = None; state.token.clear(); state.limit = PAGE;
    #[cfg(feature = "warlock")]
    {
        state.warlock_bundle = app.profile_settings.saved.warlock.as_ref()
            .and_then(|config| config.bundle.as_ref()).map(|path| path.display().to_string()).unwrap_or_default();
        state.warlock_manual = false;
    }
    if let Some(root) = &root {
        match skill_catalog::status(root) { Ok(status) => state.status = status, Err(e) => state.error = Some(format!("Could not read installed skills: {e:#}")) }
        match connector::summary(root) {
            Ok(info) => { state.has_token = info.has_token; state.environment = info.environment; state.saved_url.clone_from(&info.url); state.url = info.url; }
            Err(e) => state.error = Some(e.to_string()),
        }
    }
    let page = state.page;
    let mut tasks = vec![update(app, Action::Show(page))];
    if !app.capabilities.loaded && !app.capabilities.loading {
        app.capabilities.loading = true;
        tasks.push(Task::perform(async { tokio::task::spawn_blocking(|| skill_catalog::entries().len()).await.map_err(|e| e.to_string()) },
            |r| Message::Capability(Action::Loaded(r))));
    }
    Task::batch(tasks)
}

pub(super) fn open_skills(app: &mut Hermes) -> Task<Message> {
    app.capabilities.page = Page::Skills;
    app.update(Message::Navigate(super::Screen::Tools))
}

impl State {
    /// Plugin pages of the enabled plugins: each adds a destination to the global rail.
    pub(super) fn plugin_pages(&self) -> &[super::plugin_pages::Page] { &self.plugin_pages }
}

fn load_plugins(state: &mut State, root: &std::path::Path) {
    state.plugins_installed = hermes_engine::plugins::installed(root).unwrap_or_default();
    state.plugin_catalog = hermes_engine::plugins::updates::catalog(root);
    state.plugin_updates = hermes_engine::plugins::updates::status(root);
    state.plugin_pages = super::plugin_pages::discover(root, &state.plugins_installed);
}

/// Refresh the plugin catalog and apply plugin updates when the app starts. The gateway does the
/// same when it starts, but it may still be running from an earlier launch.
pub(super) fn at_launch(app: &Hermes) -> Task<Message> {
    let Some(root) = app.library.as_ref().map(|library| library.root().to_owned()) else { return Task::none() };
    if !app.profile_settings.saved.plugin_auto_update { return Task::none(); }
    Task::perform(async move { hermes_engine::plugins::updates::run(&root).await.map_err(|e| format!("{e:#}")) },
        |result| pressed(Action::LaunchPluginsChecked(result)))
}

fn reset_paging(state: &mut State) { state.limit = PAGE; state.detail = None; state.document = None; state.review.close(); }

fn refresh_runtime_plugins(app:&mut Hermes)->Task<Message>{
    let Ok(conn)=app.chat_connection() else{return Task::none()};
    Task::perform(async move{conn.request("commands.catalog",json!({})).await},|result|Message::Capability(Action::RuntimePlugins(result)))
}

pub(super) fn update(app: &mut Hermes, action: Action) -> Task<Message> {
    let status_conn = if matches!(&action,Action::Show(Page::Plugins)){app.chat_connection().ok()}else{None};
    let root = app.library.as_ref().map(|lib| lib.root().to_owned());
    let review_root = root.as_deref().filter(|_| review::local_root(app).is_some());
    let workspace = matches!(action, Action::DiscoverSkills).then(|| app.workspace()).flatten();
    let state = &mut app.capabilities;
    match action {
        Action::Show(page) => {
            state.revision = state.revision.wrapping_add(1); state.busy = false; state.page = page; state.error = None; state.notice = None;
            reset_paging(state);
            if page == Page::Skills { review::refresh(state, review_root); return update(app, Action::DiscoverSkills); }
            if page == Page::Plugins {
                if let Some(root) = &root { load_plugins(state, root); }
                if let Some(conn)=status_conn {return Task::perform(async move{conn.request("commands.catalog",json!({})).await},|r|Message::Capability(Action::RuntimePlugins(r)));}
            }
        }
        Action::RuntimePlugins(result)=>match result{Ok(value)=>{state.gateway_plugins=value["plugin_status"].as_array().cloned().unwrap_or_default();return super::slash::refresh(app);},Err(error)=>state.error=Some(format!("Could not refresh plugin status: {error}"))},
        Action::Search(s) => { state.search = s; reset_paging(state); }
        Action::Loaded(result) => {
            state.loading = false;
            match result {
                Ok(_) => {
                    state.loaded = true;
                    let mut sources = std::collections::BTreeMap::<&str, usize>::new();
                    let mut categories = std::collections::BTreeMap::<&str, usize>::new();
                    for e in skill_catalog::entries() { *sources.entry(&e.source).or_default() += 1; *categories.entry(&e.category).or_default() += 1; }
                    let mut sources: Vec<_> = sources.into_iter().collect(); sources.sort_by(|a, b| b.1.cmp(&a.1));
                    let mut categories: Vec<_> = categories.into_iter().collect(); categories.sort_by(|a, b| b.1.cmp(&a.1));
                    let official = sources.iter().filter(|(s, _)| skill_catalog::is_official(s)).map(|(_, n)| n).sum();
                    state.sources = std::iter::once(all("All sources")).chain(std::iter::once(facet("Official", official)))
                        .chain(sources.iter().map(|(s, n)| facet(s, *n))).collect();
                    state.categories = std::iter::once(all("All categories")).chain(categories.iter().map(|(c, n)| facet(c, *n))).collect();
                }
                Err(e) => state.error = Some(format!("Could not load the skills catalog: {e}")),
            }
        }
        Action::Source(f) => { state.source = f.value; reset_paging(state); }
        Action::Category(f) => { state.category = f.value; reset_paging(state); }
        Action::InstalledOnly(on) => { state.installed_only = on; reset_paging(state); }
        Action::SortBy(sort) => { state.sort = sort; reset_paging(state); }
        Action::ClearFilters => { state.source = None; state.category = None; state.installed_only = false; state.search.clear(); state.sort = Sort::Featured; reset_paging(state); }
        Action::More => state.limit += PAGE,
        Action::Hero(step) => {
            let n = featured().len().max(1) as isize;
            state.hero = (((state.hero as isize + step) % n + n) % n) as usize;
        }
        Action::Open(id) => {
            state.document = root.as_ref().and_then(|root| skill_catalog::document(root, &id).ok().flatten());
            state.detail = Some(id);
        }
        Action::CloseDetail => { state.detail = None; state.document = None; }
        Action::Install(id) => {
            let Some(root) = root else { return Task::none() };
            if !state.installing.insert(id.clone()) { return Task::none(); }
            state.notice = None; state.error = None;
            let key = id.clone();
            return Task::perform(async move { skill_catalog::install(&root, &key).await.map_err(|e| format!("{e:#}")) },
                move |r| Message::Capability(Action::Installed(id.clone(), r)));
        }
        Action::Installed(id, result) => {
            state.installing.remove(&id);
            let name = id.rsplit('/').next().unwrap_or(&id).to_owned();
            match result {
                Ok(status) => { state.status = status; state.notice = Some(format!("Installed {name}. Hermes can use it in your next message."));
                    if state.detail.as_deref() == Some(id.as_str()) { state.document = root.as_ref().and_then(|r| skill_catalog::document(r, &id).ok().flatten()); } }
                Err(e) => state.error = Some(format!("Could not install {name}: {e}")),
            }
        }
        Action::Enable(id, on) => {
            let Some(root) = root else { return Task::none() };
            match skill_catalog::enable(&root, &id, on) { Ok(status) => state.status = status, Err(e) => state.error = Some(format!("{e:#}")) }
        }
        Action::EnableAll(on) => {
            let Some(root) = root else { return Task::none() };
            let ids: Vec<String> = state.status.installed.iter().filter(|id| state.status.disabled.contains(*id) == on).cloned().collect();
            for id in ids { match skill_catalog::enable(&root, &id, on) { Ok(status) => state.status = status, Err(e) => { state.error = Some(format!("{e:#}")); break; } } }
        }
        Action::Remove(id) => {
            let Some(root) = root else { return Task::none() };
            match skill_catalog::remove(&root, &id) { Ok(status) => { state.status = status; state.document = None; } Err(e) => state.error = Some(format!("{e:#}")) }
        }
        Action::PluginCategory(f) => { state.plugin_category = f.value; state.limit = PAGE; }
        Action::PluginsInstalledOnly(on) => { state.plugins_installed_only = on; state.limit = PAGE; }
        Action::PluginOpen(name) => if let Some(root) = &root {
            let values = hermes_engine::plugins::config(root, &name);
            state.plugin_form = hermes_engine::plugins::config_schema(root, &name).into_iter()
                .map(|f| {
                    let v = if f.secret {
                        String::new()
                    } else {
                        values.get(&f.key).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).unwrap_or(f.default)
                    };
                    (f.key, v)
                }).collect();
            state.plugin_clear_secrets.clear();
            state.plugin_detail = Some(name); state.error = None; state.notice = None;
        },
        Action::PluginClose => { state.plugin_detail = None; state.plugin_form.clear(); state.plugin_clear_secrets.clear(); }
        Action::PluginField(key, value) => {
            if !value.trim().is_empty() { state.plugin_clear_secrets.remove(&key); }
            state.plugin_form.insert(key, value);
        }
        Action::PluginClearSecret(key) => {
            if !state.plugin_clear_secrets.remove(&key) {
                state.plugin_clear_secrets.insert(key.clone());
                state.plugin_form.insert(key, String::new());
            }
        }
        Action::PluginSaveConfig => if let (Some(library), Some(name)) = (app.library.as_ref(), &state.plugin_detail) {
            match library.save_plugin_config_form(name, &state.plugin_form, &state.plugin_clear_secrets) {
                Ok(()) => {
                    for field in hermes_engine::plugins::config_schema(library.root(), name).into_iter().filter(|f| f.secret) {
                        state.plugin_form.insert(field.key, String::new());
                    }
                    state.plugin_clear_secrets.clear();
                    state.error = None;
                    state.notice = Some("Plugin settings saved. They apply from the next message.".into());
                    return refresh_runtime_plugins(app);
                }
                Err(e) => { state.notice = None; state.error = Some(format!("{e:#}")); }
            }
        },
        Action::PluginSignIn(name) => {
            let Some(root) = root else { return Task::none() };
            if !state.plugin_busy.insert(name.clone()) { return Task::none(); }
            state.notice = Some("Finish signing in in your browser…".into()); state.error = None;
            let target = name.clone();
            return Task::perform(async move {
                hermes_engine::plugins::sign_in(&root, &target, |url: &str| { let _ = super::open_url(url); }).await.map_err(|e| format!("{e:#}"))
            }, move |r| pressed(Action::PluginSignedIn(name.clone(), r)));
        }
        Action::PluginSignedIn(name, result) => {
            state.plugin_busy.remove(&name);
            match result { Ok(n) => { state.notice = Some(format!("Signed in to {n} server{}.", if n == 1 { "" } else { "s" })); state.error = None; } Err(e) => { state.notice = None; state.error = Some(e); } }
        }
        Action::PluginReview(name) => {
            let Some(plugin) = state.plugin_catalog.iter().find(|p| p.name == name) else { return Task::none() };
            state.plugin_review = Some(PluginReview::new(plugin.clone()));
            state.error = None;
        }
        Action::PluginReviewCancel => state.plugin_review = None,
        Action::PluginCheckCompatibility => {
            let (Some(root), Some(review)) = (root, state.plugin_review.as_mut()) else { return Task::none() };
            if matches!(review.check, Compatibility::Checking | Compatibility::Checked(Ok(_))) {
                return Task::none();
            }
            review.check = Compatibility::Checking;
            let id = review.id;
            let entry = review.plugin.entry.clone();
            return Task::perform(async move {
                tokio::task::spawn_blocking(move || hermes_engine::plugins::review_catalog_plugin(&root, &entry)
                    .map(std::sync::Arc::new).map_err(|error| format!("{error:#}")))
                    .await.unwrap_or_else(|error| Err(error.to_string()))
            }, move |result| pressed(Action::PluginCompatibilityChecked(id, result)));
        }
        Action::PluginCompatibilityChecked(id, result) => {
            if let Some(review) = state.plugin_review.as_mut().filter(|review| review.id == id)
                && matches!(review.check, Compatibility::Checking)
            {
                review.check = Compatibility::Checked(result);
            }
        }
        Action::PluginConfirm(id) => {
            let (Some(root), Some(review)) = (root, state.plugin_review.as_ref().filter(|review| review.id == id))
                else { return Task::none() };
            let name = review.plugin.name.clone();
            if state.plugin_busy.contains(&name) { return Task::none(); }
            // A refresh can change the source, revision or disclosure of the reviewed item.
            state.plugin_catalog = hermes_engine::plugins::updates::catalog(&root);
            let plugin = match recheck(&state.plugin_catalog, &review.plugin) {
                Recheck::Reviewed(plugin) => plugin,
                Recheck::Moved(plugin) => {
                    state.plugin_review = Some(PluginReview::new(plugin.clone()));
                    state.error = None;
                    state.notice = Some(format!("The catalog changed {} while you were reviewing it. Review the current entry before installing.", display(plugin)));
                    return Task::none();
                }
                Recheck::Withdrawn => {
                    state.plugin_review = None;
                    state.notice = None;
                    state.error = Some(format!("{name} is no longer offered by the plugin catalog, so nothing was installed."));
                    return Task::none();
                }
            };
            let Compatibility::Checked(Ok(prepared)) = &review.check else { return Task::none() };
            let prepared = prepared.clone();
            state.plugin_review = None;
            state.plugin_busy.insert(name.clone());
            state.error = None; state.notice = Some(format!("Installing {}…", display(plugin)));
            return Task::perform(async move {
                tokio::task::spawn_blocking(move || prepared.install(&root).map(|p| {
                    let parts = [(!p.servers.is_empty()).then(|| format!("{} MCP server{}", p.servers.len(), if p.servers.len() == 1 { "" } else { "s" })),
                        (!p.skills.is_empty()).then(|| format!("{} skill{}", p.skills.len(), if p.skills.len() == 1 { "" } else { "s" }))];
                    let parts: Vec<String> = parts.into_iter().flatten().collect();
                    format!("Installed {} at {}{}", p.title, &p.sha[..8], if parts.is_empty() { String::new() } else { format!(" · {}", parts.join(" · ")) })
                }).map_err(|e| format!("{e:#}"))).await.unwrap_or_else(|e| Err(e.to_string()))
            }, move |result| pressed(Action::PluginInstalled(name.clone(), result)));
        }
        Action::PluginInstalled(name, result) => {
            state.plugin_busy.remove(&name);
            let succeeded=result.is_ok();
            match result { Ok(note) => { state.notice = Some(note); state.error = None; } Err(e) => { state.notice = None; state.error = Some(e); } }
            if let Some(root) = &root { load_plugins(state, root); }
            if succeeded{return refresh_runtime_plugins(app);}
        }
        Action::PluginsCheck => {
            let Some(root) = root else { return Task::none() };
            if state.plugin_checking { return Task::none(); }
            state.plugin_checking = true; state.error = None; state.notice = Some("Checking for plugin updates…".into());
            return Task::perform(async move { hermes_engine::plugins::updates::run(&root).await.map_err(|e| format!("{e:#}")) },
                |result| pressed(Action::PluginsChecked(result)));
        }
        Action::PluginsChecked(result) => {
            state.plugin_checking = false;
            match result {
                Ok(status) => {
                    state.notice = Some(hermes_engine::plugins::updates::summary(&status.outcomes).unwrap_or_else(|| "Every installed plugin is up to date.".into()));
                    let updated = status.outcomes.iter().any(|o| matches!(o, hermes_engine::plugins::updates::Outcome::Updated { .. }));
                    if let Some(root) = &root { load_plugins(state, root); }
                    if updated { return refresh_runtime_plugins(app); }
                }
                Err(e) => { state.notice = None; state.error = Some(e); }
            }
        }
        // A launch refresh speaks only when something changed; a failed fetch keeps the cached catalog.
        Action::LaunchPluginsChecked(result) => {
            let Ok(status) = result else { return Task::none() };
            if let Some(root) = &root { load_plugins(state, root); }
            if let Some(line) = hermes_engine::plugins::updates::summary(&status.outcomes) { app.note(line); }
            if status.outcomes.iter().any(|o| matches!(o, hermes_engine::plugins::updates::Outcome::Updated { .. })) {
                return refresh_runtime_plugins(app);
            }
        }
        Action::PluginEnable(name, on) => if let Some(root) = &root {
            if let Err(e) = hermes_engine::plugins::set_enabled(root, &name, on) { state.error = Some(format!("{e:#}")); }
            load_plugins(state, root);
            return refresh_runtime_plugins(app);
        },
        Action::PluginRemove(name) => {
            let Some(root) = root else { return Task::none() };
            if !state.plugin_busy.insert(name.clone()) { return Task::none(); }
            state.error = None; state.notice = Some("Removing the plugin…".into());
            let removed = name.clone();
            // Windows may have to wait for the plugin to stop.
            return Task::perform(async move {
                tokio::task::spawn_blocking(move || hermes_engine::plugins::uninstall(&root, &removed).map(|()| "Plugin removed.".to_owned()).map_err(|e| format!("{e:#}"))).await.unwrap_or_else(|e| Err(e.to_string()))
            }, move |result| pressed(Action::PluginInstalled(name.clone(), result)));
        }
        #[cfg(feature = "warlock")]
        Action::WarlockBundle(value) => state.warlock_bundle = value,
        #[cfg(feature = "warlock")]
        Action::WarlockManual => state.warlock_manual = !state.warlock_manual,
        #[cfg(feature = "warlock")]
        Action::WarlockEnable(_) | Action::WarlockUseMcp(_) | Action::WarlockSaveBundle => {
            let Some(root) = root else { return Task::none() };
            let update = ProfileSettings::update_warlock(&root, |warlock| match action {
                Action::WarlockEnable(enabled) => warlock.enabled = enabled,
                Action::WarlockUseMcp(use_mcp) => warlock.use_mcp = use_mcp,
                Action::WarlockSaveBundle => {
                    let path = state.warlock_bundle.trim();
                    warlock.bundle = (!path.is_empty()).then(|| std::path::PathBuf::from(path));
                }
                _ => unreachable!("Warlock settings control"),
            });
            match update {
                Ok(saved) => app.profile_settings.saved = saved,
                Err(error) => state.error = Some(error.to_string()),
            }
        }
        Action::Toolset(key, on) => {
            let Some(root) = root else { return Task::none() };
            let mut changes = serde_json::Map::new(); changes.insert(key.into(), json!(on));
            match ProfileSettings::update(&root, &changes) { Ok(saved) => app.profile_settings.saved = saved, Err(e) => state.error = Some(format!("{e:#}")) }
        }
        Action::DiscoverSkills => {
            let Some(path) = workspace else { state.local.clear(); return Task::none() };
            state.revision = state.revision.wrapping_add(1); let rev = state.revision;
            return Task::perform(async move { tokio::task::spawn_blocking(move || {
                let ctx = tools::Context::new(path)?; tools::invoke("skills_list", &json!({}), &ctx)
            }).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string()) }, move |r| Message::Capability(Action::SkillsReady(rev, r)));
        }
        Action::SkillsReady(rev, result) if rev == state.revision => {
            if let Ok(value) = result { state.local = value["skills"].as_array().cloned().unwrap_or_default(); }
        }
        Action::Url(s) => { state.url = s; state.tools.clear(); state.revision = state.revision.wrapping_add(1); state.busy = false; }
        Action::Token(s) => { state.tools.clear(); state.token = s; state.revision = state.revision.wrapping_add(1); state.busy = false; }
        Action::Save(clear) => {
            let Some(root) = root else { return Task::none() };
            let url = if clear { "" } else { &state.url };
            match connector::save(&root, url, &state.token, clear) {
                Ok(info) => { state.saved_url.clone_from(&info.url); state.url = info.url; state.token.clear(); state.environment = info.environment; state.has_token = info.has_token; state.tools.clear(); state.error = None;
                    state.notice = Some(if clear { "Disconnected the MCP server.".into() } else { "MCP server settings saved.".into() }); }
                Err(e) => state.error = Some(e.to_string()),
            }
            state.revision = state.revision.wrapping_add(1); state.busy = false;
        }
        Action::DiscoverTools => {
            if !can_discover(state) { return Task::none(); }
            let Some(root) = root else { return Task::none() };
            state.revision = state.revision.wrapping_add(1); let rev = state.revision; state.busy = true; state.error = None;
            return Task::perform(async move { connector::discover(&root).await.map_err(|e| e.to_string()) }, move |r| Message::Capability(Action::ToolsReady(rev, r)));
        }
        Action::Review(action) if app.screen == super::Screen::Tools && state.page == Page::Skills && state.detail.is_none() =>
            return review::update(state, review_root, action),
        Action::ToolsReady(rev, r) if rev == state.revision => { state.busy = false; match r { Ok(tools) => state.tools = tools, Err(e) => state.error = Some(e) } }
        _ => {}
    }
    Task::none()
}

// ---------------------------------------------------------------- queries
fn featured() -> Vec<&'static Entry> {
    let mut picks: Vec<_> = skill_catalog::entries().iter().filter(|e| e.featured > 0).collect();
    picks.sort_by_key(|e| e.featured); picks
}
fn installed(state: &State, e: &Entry) -> bool { state.status.installed.contains(&e.id) }
fn enabled(state: &State, e: &Entry) -> bool { installed(state, e) && !state.status.disabled.contains(&e.id) }
fn source_label(source: &str) -> &str { match source { "built-in" => "Built-in", "optional" => "Official", other => other } }

/// Discover view = no search, no facet. Anything else is a flat filtered grid.
fn narrowed(state: &State) -> bool {
    !state.search.trim().is_empty() || state.source.is_some() || state.category.is_some() || state.installed_only || state.sort != Sort::Featured
}
fn filtered(state: &State) -> Vec<&'static Entry> {
    let terms: Vec<String> = state.search.to_lowercase().split_whitespace().map(str::to_owned).collect();
    let mut rows: Vec<&Entry> = skill_catalog::entries().iter().filter(|e| {
        (match state.source.as_deref() { None => true, Some("Official") => skill_catalog::is_official(&e.source), Some(s) => e.source == s })
            && state.category.as_deref().is_none_or(|c| e.category == c)
            && (!state.installed_only || installed(state, e))
            && terms.iter().all(|t| e.name.to_lowercase().contains(t) || e.description.to_lowercase().contains(t) || e.category.to_lowercase().contains(t) || e.author.to_lowercase().contains(t))
    }).collect();
    let rank = |e: &Entry| (e.featured == 0, !skill_catalog::is_official(&e.source));
    match state.sort {
        Sort::Featured => rows.sort_by_key(|e| rank(e)),
        Sort::Name => rows.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
        Sort::Installed => rows.sort_by_key(|e| (!installed(state, e), rank(e))),
    }
    rows
}

// ---------------------------------------------------------------- view
fn pressed(action: Action) -> Message { Message::Capability(action) }

pub(super) fn view(app: &Hermes) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let skills_count = state.status.installed.len();
    // The Tools page lists toolsets, so its badge counts the toolsets that are switched on.
    let saved = serde_json::to_value(&app.profile_settings.saved).unwrap_or_default();
    let tools_count = TOOLSETS.iter().filter(|(key, _, _)| saved[*key].as_bool().unwrap_or(false)).count();
    let pages = [(Page::Skills, "Skills", Some(skills_count)), (Page::Plugins, "Plugins", None), (Page::Connectors, "Connectors", None), (Page::Toolsets, "Tools", Some(tools_count))];
    let mut tabs = row![].spacing(4).align_y(Alignment::Center);
    for (page, name, meta) in pages {
        let active = state.page == page;
        let mut label = row![text(name).size(13).font(ui::medium()).color(if active { p.foreground } else { p.muted })].spacing(6).align_y(Alignment::Center);
        if let Some(n) = meta { label = label.push(text(n.to_string()).size(11).color(p.muted)); }
        tabs = tabs.push(button(label).padding([5, 11]).on_press(pressed(Action::Show(page)))
            .style(move |_, status| button::Style { background: (active || status == button::Status::Hovered).then_some(p.ink(if active { 0.09 } else { 0.05 }).into()),
                text_color: p.foreground, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }));
    }
    // PageHeader: the H1 in the display face, then the tab bar under it.
    // The portal's PageTabs: equal-width tabs over a hairline, the brand underline on the open one.
    let tabs: Element<'_, Message> = if app.artwork.is_some() {
        super::portal_shell::page_tabs(pages.iter().map(|(page, name, meta)| (*name, meta.map(|n| n.to_string()), Some(pressed(Action::Show(*page))), state.page == *page)).collect(), app.dark)
    } else { tabs.into() };
    let mut body = column![text("Capabilities").size(40).font(crate::appearance::DISPLAY_FONT).line_height(1.1), tabs].spacing(20);
    if let Some(err) = &state.error { body = body.push(banner(err, p.accent, p)); }
    if let Some(note) = &state.notice { body = body.push(banner(note, p.muted, p)); }
    body = body.push(match state.page {
        Page::Skills => skills(app),
        Page::Plugins => plugins(app),
        Page::Connectors => connectors(app),
        Page::Toolsets => toolsets(app),
    });
    super::settings::quiet_scroll(container(body).width(Fill).max_width(1080).padding(iced::Padding { top: 60.0, right: 36.0, bottom: 32.0, left: 36.0 })).height(Fill).into()
}

fn banner<'a>(message: &'a str, accent: Color, p: ui::Palette) -> Element<'a, Message> {
    container(text(message).size(12).color(p.foreground)).padding([8, 12]).width(Fill)
        .style(move |_| ui::panel(Color { a: 0.07, ..accent }, 6.0, Some(Color { a: 0.25, ..accent }))).into()
}

fn search_bar<'a>(placeholder: &'a str, value: &'a str, p: ui::Palette, trailing: Element<'a, Message>) -> Element<'a, Message> {
    container(row![ui::icon("search", 14, p.muted),
        text_input(placeholder, value).on_input(|s| pressed(Action::Search(s))).size(14).padding([6, 0])
            .style(move |_, _| text_input::Style { background: Color::TRANSPARENT.into(), border: Border::default(), icon: p.muted, placeholder: p.muted, value: p.foreground, selection: Color { a: 0.25, ..p.accent } }),
        trailing].spacing(8).align_y(Alignment::Center))
        .padding([4, 12]).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))).into()
}

fn skills(app: &Hermes) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    if let Some(id) = &state.detail { return detail(app, id); }
    if review::is_open(app) { return review::detail(app); }
    let all_on = !state.status.installed.is_empty() && state.status.disabled.is_empty();
    let bulk = row![text("All").size(12).color(p.muted), toggler(all_on).size(15).on_toggle(|on| pressed(Action::EnableAll(on)))].spacing(6).align_y(Alignment::Center);
    let mut col = column![search_bar("Search skills…", &state.search, p, bulk.into())].spacing(14);
    if let Some(shelf) = review::shelf(app) { col = col.push(shelf); }
    if !state.loaded {
        return col.push(container(text(if state.loading { "Loading the skills catalog…" } else { "The skills catalog is unavailable." }).size(13).color(p.muted)).padding(30).center_x(Fill)).into();
    }
    let sort_options = [Sort::Featured, Sort::Name, Sort::Installed];
    let selected_source = state.sources.iter().find(|f| f.value.as_deref() == state.source.as_deref() || (f.value.is_none() && state.source.is_none())).cloned();
    let selected_category = state.categories.iter().find(|f| f.value == state.category).cloned();
    let filters = row![
        pick_list(state.sources.clone(), selected_source, |f| pressed(Action::Source(f))).text_size(12).padding([5, 9]),
        pick_list(state.categories.clone(), selected_category, |f| pressed(Action::Category(f))).text_size(12).padding([5, 9]),
        row![toggler(state.installed_only).size(15).on_toggle(|on| pressed(Action::InstalledOnly(on))), text("Installed").size(12)].spacing(6).align_y(Alignment::Center),
        Space::new().width(Fill),
        pick_list(sort_options, Some(state.sort), |s| pressed(Action::SortBy(s))).text_size(12).padding([5, 9]),
    ].spacing(10).align_y(Alignment::Center);
    col = col.push(filters);
    if narrowed(state) {
        let rows = filtered(state);
        if rows.is_empty() {
            return col.push(column![text("No skills match").size(15), text("Try another search or clear the filters.").size(12).color(p.muted),
                button(text("Clear filters").size(12)).on_press(pressed(Action::ClearFilters))].spacing(8).align_x(Alignment::Center).width(Fill).padding(30)).into();
        }
        col = col.push(text(format!("{} skills", fmt_count(rows.len()))).size(12).color(p.muted));
        col = col.push(grid(app, rows.iter().take(state.limit).copied().collect()));
        if rows.len() > state.limit { col = col.push(container(button(text("More").size(12)).on_press(pressed(Action::More)).style(ui::quiet_button)).center_x(Fill)); }
        return col.into();
    }
    // Discover: featured carousel, project skills, installed, then official shelves.
    let picks = featured();
    if !picks.is_empty() {
        col = col.push(text("Discover Skills").size(17).font(ui::medium())).push(hero(app, picks[state.hero % picks.len()], picks.len()));
    }
    if !state.local.is_empty() {
        let mut list = column![section("In this project", "Skills found in the open project folder.", None, p)].spacing(8);
        for skill in &state.local {
            list = list.push(container(column![text(skill["name"].as_str().unwrap_or_default().to_owned()).size(14).font(ui::medium()),
                text(skill["description"].as_str().unwrap_or_default().to_owned()).size(12).color(p.muted)].spacing(3)).padding(12).width(Fill)
                .style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
        }
        col = col.push(list);
    }
    let installed_rows: Vec<&Entry> = skill_catalog::entries().iter().filter(|e| installed(state, e) && e.featured == 0).collect();
    if !installed_rows.is_empty() {
        col = col.push(section("Installed", "Skills Hermes can use now. Switch one off to hide it from the agent.", Some(Action::InstalledOnly(true)), p))
            .push(grid(app, installed_rows.into_iter().take(SHELF).collect()));
    }
    let mut shelves: Vec<(&str, Vec<&Entry>)> = Vec::new();
    for e in skill_catalog::entries().iter().filter(|e| e.source == "optional") {
        match shelves.iter_mut().find(|(c, _)| *c == e.category) { Some((_, v)) => v.push(e), None => shelves.push((&e.category, vec![e])) }
    }
    shelves.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    for (category, items) in shelves.into_iter().take(6) {
        let facet = Facet { value: Some(category.to_owned()), label: category.to_owned() };
        col = col.push(section(category, &format!("Official skills for {}.", category.to_lowercase()), Some(Action::Category(facet)), p))
            .push(grid(app, items.into_iter().take(SHELF).collect()));
    }
    col = col.push(container(button(text(format!("Browse all {} skills", fmt_count(skill_catalog::entries().len()))).size(13)).padding([8, 14])
        .on_press(pressed(Action::SortBy(Sort::Name)))).center_x(Fill));
    col.into()
}

fn fmt_count(n: usize) -> String {
    let s = n.to_string(); let mut out = String::new();
    for (i, c) in s.chars().enumerate() { if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); } out.push(c); }
    out
}

fn section<'a>(title: &str, blurb: &str, see_all: Option<Action>, p: ui::Palette) -> Element<'a, Message> {
    let mut head = row![column![text(title.to_owned()).size(16).font(ui::medium()), text(blurb.to_owned()).size(12).color(p.muted)].spacing(2), Space::new().width(Fill)].align_y(Alignment::End);
    if let Some(action) = see_all {
        head = head.push(button(row![text("See all").size(12).color(p.accent), ui::icon("chevron-right", 11, p.accent)].spacing(3).align_y(Alignment::Center))
            .on_press(pressed(action)).style(ui::quiet_button));
    }
    container(head).padding(iced::Padding { top: 10.0, ..Default::default() }).into()
}

fn hero(app: &Hermes, entry: &'static Entry, count: usize) -> Element<'static, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let backdrop: Element<'static, Message> = match artwork(entry) {
        Some(handle) => image(handle).content_fit(ContentFit::Fill).width(Fill).height(260).into(),
        None => container(Space::new().width(Fill).height(260)).style(move |_| ui::panel(Color { a: 0.85, ..p.accent }, 0.0, None)).into(),
    };
    let shade = container(Space::new().width(Fill).height(260)).style(|_| container::Style {
        background: Some(iced::Background::Gradient(iced::Gradient::Linear(iced::gradient::Linear::new(0.0)
            .add_stop(0.0, Color { a: 0.78, ..Color::BLACK }).add_stop(0.65, Color::TRANSPARENT)))), ..Default::default() });
    let action: Element<'static, Message> = install_control(state, entry, true, p);
    let info = column![
        text("FEATURED").size(10).font(ui::medium()).color(Color { a: 0.8, ..Color::WHITE }),
        text(entry.name.clone()).size(26).font(ui::medium()).color(Color::WHITE),
        text(clip(&entry.description, 140)).size(13).color(Color { a: 0.9, ..Color::WHITE }),
        row![action, button(text("Details").size(12).color(Color::WHITE)).padding([5, 12]).on_press(pressed(Action::Open(entry.id.clone())))
            .style(|_, _| button::Style { background: Some(Color { a: 0.18, ..Color::WHITE }.into()), text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() })].spacing(8),
    ].spacing(6).max_width(520);
    let arrow = |glyph: &'static str, step: isize| button(ui::icon(glyph, 14, Color::WHITE)).padding(6).on_press(pressed(Action::Hero(step)))
        .style(|_, _| button::Style { background: Some(Color { a: 0.25, ..Color::BLACK }.into()), text_color: Color::WHITE, border: Border { radius: 14.0.into(), ..Default::default() }, ..Default::default() });
    let mut dots = row![].spacing(5);
    for i in 0..count { let on = i == state.hero % count; dots = dots.push(container(Space::new().width(if on { 16 } else { 6 }).height(6))
        .style(move |_| ui::panel(Color { a: if on { 1.0 } else { 0.5 }, ..Color::WHITE }, 3.0, None))); }
    let overlay = column![
        row![Space::new().width(Fill), arrow("chevron-left", -1), arrow("chevron-right", 1)].spacing(6),
        Space::new().height(Fill),
        row![info, Space::new().width(Fill), dots].align_y(Alignment::End),
    ].padding(20).height(260);
    container(stack![backdrop, shade, overlay]).width(Fill).height(260).clip(true)
        .style(move |_| container::Style { border: Border { radius: 12.0.into(), width: 1.0, color: p.border }, ..Default::default() }).into()
}

fn clip(value: &str, max: usize) -> String {
    let flat = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max { flat } else { format!("{}…", flat.chars().take(max - 1).collect::<String>().trim_end()) }
}

fn install_control(state: &State, entry: &'static Entry, prominent: bool, p: ui::Palette) -> Element<'static, Message> {
    if installed(state, entry) {
        let on = enabled(state, entry); let id = entry.id.clone();
        return row![text(if on { "On" } else { "Off" }).size(11).color(if prominent { Color::WHITE } else { p.muted }),
            toggler(on).size(15).on_toggle(move |v| pressed(Action::Enable(id.clone(), v)))].spacing(5).align_y(Alignment::Center).into();
    }
    if state.installing.contains(&entry.id) { return text("Installing…").size(12).color(if prominent { Color::WHITE } else { p.muted }).into(); }
    if !skill_catalog::can_install(&entry.id) {
        return button(row![text("Get").size(12), ui::icon("link-external", 11, p.accent)].spacing(4)).padding([4, 10])
            .on_press_maybe((!entry.docs.is_empty()).then(|| Message::Link(entry.docs.clone()))).style(ui::quiet_button).into();
    }
    button(row![ui::icon("add", 12, Color::WHITE), text("Install").size(12).color(Color::WHITE)].spacing(4).align_y(Alignment::Center)).padding([4, 10])
        .on_press(pressed(Action::Install(entry.id.clone())))
        .style(move |_, status| button::Style { background: Some(Color { a: if status == button::Status::Hovered { 0.85 } else { 1.0 }, ..p.accent }.into()),
            text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }).into()
}

fn card(app: &Hermes, entry: &'static Entry) -> Element<'static, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let chip = |label: String| container(text(label).size(10).color(p.muted)).padding([2, 6]).style(move |_| ui::panel(p.secondary, 4.0, None));
    let mut tags = row![chip(source_label(&entry.source).to_owned())].spacing(5);
    if !entry.category.is_empty() && entry.category != "Other" { tags = tags.push(chip(entry.category.clone())); }
    let byline = if entry.author.is_empty() { String::new() } else { format!("{}{}", clip(&entry.author, 28), if entry.version.is_empty() { String::new() } else { format!(" · v{}", entry.version) }) };
    let content = column![
        tags,
        text(entry.name.clone()).size(14).font(ui::medium()),
        text(clip(&entry.description, 120)).size(12).color(p.muted).height(Length::Fixed(48.0)),
        row![text(byline).size(11).color(p.muted), Space::new().width(Fill), install_control(state, entry, false, p)].align_y(Alignment::Center),
    ].spacing(7);
    button(content).padding(14).width(Fill).on_press(pressed(Action::Open(entry.id.clone())))
        .style(move |_, status| button::Style { background: Some(p.card.into()), text_color: p.foreground,
            border: Border { radius: 10.0.into(), width: 1.0, color: if status == button::Status::Hovered { Color { a: 0.5, ..p.accent } } else { p.border } }, ..Default::default() }).into()
}

fn grid(app: &Hermes, entries: Vec<&'static Entry>) -> Element<'static, Message> {
    let mut rows = column![].spacing(12);
    for chunk in entries.chunks(3) {
        let mut line = row![].spacing(12);
        for entry in chunk { line = line.push(container(card(app, entry)).width(Fill)); }
        for _ in chunk.len()..3 { line = line.push(Space::new().width(Fill)); }
        rows = rows.push(line);
    }
    rows.into()
}

fn detail<'a>(app: &'a Hermes, id: &'a str) -> Element<'a, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let back = button(row![ui::icon("chevron-left", 12, p.muted), text("Skills").size(12).color(p.muted)].spacing(4).align_y(Alignment::Center))
        .on_press(pressed(Action::CloseDetail)).style(ui::quiet_button);
    let Some(entry) = skill_catalog::entries().iter().find(|e| e.id == id) else {
        return column![back, text("This skill is no longer in the catalog.").size(13)].spacing(12).into();
    };
    let mut meta = column![].spacing(4);
    for (label, value) in [("Source", source_label(&entry.source).to_owned()), ("Category", entry.category.clone()), ("Author", entry.author.clone()),
        ("Version", entry.version.clone()), ("Platforms", entry.platforms.join(", "))] {
        if !value.is_empty() { meta = meta.push(row![text(label).size(12).color(p.muted).width(90), text(value).size(12)]); }
    }
    let mut actions = row![install_control(state, entry, false, p)].spacing(8).align_y(Alignment::Center);
    if installed(state, entry) && entry.source != "built-in" {
        actions = actions.push(button(text("Remove").size(12)).padding([4, 10]).on_press(pressed(Action::Remove(entry.id.clone()))).style(ui::quiet_button));
    }
    if !entry.docs.is_empty() {
        actions = actions.push(button(row![text("Documentation").size(12).color(p.accent), ui::icon("link-external", 11, p.accent)].spacing(4))
            .on_press(Message::Link(entry.docs.clone())).style(ui::quiet_button));
    }
    let doc: Element<'a, Message> = match &state.document {
        Some(doc) => container(text(doc.as_str()).size(12).font(iced::Font::MONOSPACE)).padding(14).width(Fill)
            .style(move |_| ui::panel(p.secondary, 8.0, Some(p.border))).into(),
        None => text(if installed(state, entry) { "The skill document is not stored locally." } else { "Install this skill to read its full instructions here." }).size(12).color(p.muted).into(),
    };
    let mut col = column![back];
    if let Some(art) = artwork(entry) { col = col.push(container(image(art).content_fit(ContentFit::Fill).width(Fill).height(220)).clip(true)
        .style(|_| container::Style { border: Border { radius: 10.0.into(), ..Default::default() }, ..Default::default() })); }
    col.push(text(entry.name.clone()).size(24).font(ui::medium()))
        .push(text(entry.description.clone()).size(14).color(p.muted))
        .push(actions).push(rule::horizontal(1)).push(meta).push(doc).spacing(14).into()
}

struct PluginReview {
    id: uuid::Uuid,
    plugin: Plugin,
    check: Compatibility,
}

impl PluginReview {
    fn new(plugin: Plugin) -> Self {
        Self { id: uuid::Uuid::new_v4(), plugin, check: Compatibility::Unchecked }
    }
}

enum Compatibility {
    Unchecked,
    Checking,
    Checked(Result<std::sync::Arc<hermes_engine::plugins::ReviewedCatalogPlugin>, String>),
}

#[derive(Debug, PartialEq)]
enum Recheck<'a> {
    Reviewed(&'a Plugin),
    Moved(&'a Plugin),
    Withdrawn,
}

fn recheck<'a>(catalog: &'a [Plugin], reviewed: &Plugin) -> Recheck<'a> {
    match catalog.iter().find(|plugin| plugin.name == reviewed.name) {
        Some(plugin) if plugin == reviewed => Recheck::Reviewed(plugin),
        Some(plugin) => Recheck::Moved(plugin),
        None => Recheck::Withdrawn,
    }
}

fn plugin_review<'a>(app: &'a Hermes, review: &'a PluginReview) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let plugin = &review.plugin;
    let source = if plugin.entry.subdir.is_empty() { plugin.entry.repo.clone() } else { format!("{} · {}", plugin.entry.repo, plugin.entry.subdir) };
    let mut body = column![
        text(display(plugin)).size(18).font(ui::medium()),
        text(format!("Revision {}", plugin.entry.sha)).size(12).color(p.muted),
        text(source).size(12).color(p.muted),
    ].spacing(8);
    if !plugin.platforms.is_empty() { body = body.push(text(format!("Runs on {}", plugin.platforms.join(", "))).size(12).color(p.muted)); }
    body = body.push(text(if plugin.description.trim().is_empty() { "The catalog gives no description for this plugin.".to_owned() } else { plugin.description.clone() }).size(13));
    let check = match &review.check {
        Compatibility::Unchecked => button(text("Check compatibility").size(12)).on_press(pressed(Action::PluginCheckCompatibility)),
        Compatibility::Checking => button(text("Checking package…").size(12)),
        Compatibility::Checked(Err(error)) => {
            body = body.push(text(error).size(12));
            button(text("Check again").size(12)).on_press(pressed(Action::PluginCheckCompatibility))
        }
        Compatibility::Checked(Ok(prepared)) => {
            if let Some(areas) = &prepared.unavailable_desktop_areas {
                body = body.push(text(format!("Unavailable in Mercury: {areas}")).size(12));
            }
            button(text(review_install_label(&app.capabilities, plugin)).size(12))
                .on_press(pressed(Action::PluginConfirm(review.id)))
        }
    };
    body = body.push(row![
        check.padding([5, 12]),
        Space::new().width(Fill),
        button(text("Cancel").size(12)).padding([5, 10]).style(ui::quiet_button).on_press(pressed(Action::PluginReviewCancel)),
    ].spacing(8).align_y(Alignment::Center));
    container(body).padding(14).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))).into()
}

fn review_install_label(state: &State, plugin: &Plugin) -> &'static str {
    if state.plugins_installed.iter().any(|installed| installed.name == plugin.name) {
        "Update to this revision"
    } else {
        "Install this revision"
    }
}

fn display(plugin: &Plugin) -> String { if plugin.entry.title.is_empty() { plugin.name.clone() } else { plugin.entry.title.clone() } }

fn plugin_field_placeholder<'a>(
    field: &'a hermes_engine::plugins::Field,
    secret_state: Option<hermes_engine::plugins::SecretState>,
    clearing: bool,
) -> &'a str {
    if field.secret && clearing {
        "will clear on save"
    } else if secret_state == Some(hermes_engine::plugins::SecretState::Unreadable) {
        "saved (unreadable) · paste to replace"
    } else if secret_state == Some(hermes_engine::plugins::SecretState::Saved) {
        "saved · paste to replace"
    } else if field.default.is_empty() {
        &field.kind
    } else {
        &field.default
    }
}

fn plugin_detail<'a>(app: &'a Hermes, name: &'a str) -> Element<'a, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let root = app.library.as_ref().map(|l| l.root().to_owned()).unwrap_or_default();
    let Some(record) = state.plugins_installed.iter().find(|i| i.name == name) else { return Space::new().into() };
    let catalog = state.plugin_catalog.iter().find(|p| p.name == name);
    let busy = state.plugin_busy.contains(name);
    let mut actions = row![].spacing(8).align_y(Alignment::Center);
    if let Some(entry) = catalog && hermes_engine::plugins::update_available(record, &entry.entry.sha) {
        actions = actions.push(button(text(if busy { "Updating…" } else { "Update" }).size(12)).padding([5, 12]).on_press_maybe((!busy).then(|| pressed(Action::PluginReview(name.to_owned())))));
    }
    let http = hermes_engine::plugins::http_servers(&root, name).unwrap_or_default();
    if !http.is_empty() {
        let signed = hermes_engine::plugins::signed_in(&root, name);
        actions = actions.push(button(text(if busy { "Signing in…" } else if signed { "Sign in again" } else { "Sign in" }).size(12)).padding([5, 12]).style(ui::quiet_button)
            .on_press_maybe((!busy).then(|| pressed(Action::PluginSignIn(name.to_owned())))));
    }
    actions = actions.push(Space::new().width(Fill)).push(button(text("Close").size(12)).padding([5, 10]).style(ui::quiet_button).on_press(pressed(Action::PluginClose)));
    let facts = format!("{} · version {} · pinned {} · {} server{} · {} skill{}", if record.enabled { "On" } else { "Off" }, if record.version.is_empty() { "—" } else { &record.version },
        &record.sha[..record.sha.len().min(8)], record.servers.len(), if record.servers.len() == 1 { "" } else { "s" }, record.skills.len(), if record.skills.len() == 1 { "" } else { "s" });
    let mut body = column![text(record.title.clone()).size(18).font(ui::medium()), text(facts).size(12).color(p.muted)].spacing(8);
    if !record.description.is_empty() { body = body.push(text(record.description.clone()).size(13).color(p.muted)); }
    if !record.skills.is_empty() { body = body.push(text(format!("Skills: {}", record.skills.join(", "))).size(12).color(p.muted)); }
    let schema = hermes_engine::plugins::config_schema(&root, name);
    if !schema.is_empty() {
        let secret_states = hermes_engine::plugins::secret_states(&root, name);
        body = body.push(text("Settings").size(13).font(ui::medium()));
        for field in schema {
            let value = state.plugin_form.get(&field.key).cloned().unwrap_or_default();
            let key = field.key.clone();
            let secret_state = field.secret.then(|| secret_states.get(&field.key).copied().unwrap_or(hermes_engine::plugins::SecretState::Unset));
            let clearing = state.plugin_clear_secrets.contains(&field.key);
            let placeholder = plugin_field_placeholder(&field, secret_state, clearing);
            let input = text_input(placeholder, &value).secure(field.secret).size(13).padding([6, 9]).width(320)
                .on_input(move |v| pressed(Action::PluginField(key.clone(), v)));
            let mut control = row![input].spacing(8).align_y(Alignment::Center);
            if matches!(secret_state, Some(hermes_engine::plugins::SecretState::Saved | hermes_engine::plugins::SecretState::Unreadable)) {
                let clear_key = field.key.clone();
                control = control.push(button(text(if clearing { "Undo" } else { "Clear" }).size(11)).padding([5, 9]).style(ui::quiet_button)
                    .on_press(pressed(Action::PluginClearSecret(clear_key))));
            }
            body = body.push(row![column![text(field.key.clone()).size(13), text(field.description.clone()).size(11).color(p.muted)].spacing(2).width(Fill), control].spacing(16).align_y(Alignment::Center));
        }
        body = body.push(row![Space::new().width(Fill), button(text("Save settings").size(12)).padding([5, 12]).on_press(pressed(Action::PluginSaveConfig))]);
    }
    body = body.push(actions);
    container(body).padding(16).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(Color { a: 0.4, ..p.accent }))).into()
}

/// "Plugins update at launch and daily · checked 3 hours ago  [Check now]" above the catalog.
fn update_line(app: &Hermes, p: ui::Palette) -> Element<'_, Message> {
    let state = &app.capabilities;
    let auto = app.profile_settings.saved.plugin_auto_update;
    let checked = state.plugin_updates.checked_at.map_or_else(|| "not checked yet".to_owned(), |at| format!("checked {}", ago(chrono::Utc::now().timestamp() - at)));
    let mut line = format!("{} · {checked}", if auto { "Plugins update at launch and daily to the catalog’s versions" } else { "Automatic plugin updates are off" });
    if let Some(error) = &state.plugin_updates.catalog_error { line.push_str(&format!(" · newest catalog unavailable ({error})")); }
    row![
        text(line).size(12).color(p.muted).width(Fill),
        button(text(if state.plugin_checking { "Checking…" } else { "Check now" }).size(12)).padding([4, 10]).style(ui::quiet_button)
            .on_press_maybe((!state.plugin_checking).then_some(pressed(Action::PluginsCheck))),
    ].spacing(10).align_y(Alignment::Center).into()
}

fn ago(seconds: i64) -> String {
    let (n, unit) = match seconds.max(0) { s if s < 90 => return "just now".into(), s if s < 5400 => (s / 60, "minute"), s if s < 129_600 => (s / 3600, "hour"), s => (s / 86_400, "day") };
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn plugins(app: &Hermes) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for plugin in &state.plugin_catalog { *counts.entry(&plugin.category).or_default() += 1; }
    let stock = hermes_gateway::stock_plugins::has_memory_plugin();
    if stock { *counts.entry("Memory").or_default() += 1; }
    let options: Vec<Facet> = std::iter::once(all("All categories")).chain(counts.iter().map(|(c, n)| facet(c, *n))).collect();
    let selected = options.iter().find(|f| f.value == state.plugin_category).cloned();
    let terms: Vec<String> = state.search.to_lowercase().split_whitespace().map(str::to_owned).collect();
    let installed = |name: &str| state.plugins_installed.iter().find(|i| i.name == name);
    let rows: Vec<&Plugin> = state.plugin_catalog.iter().filter(|plugin| state.plugin_category.as_deref().is_none_or(|c| plugin.category == c)
        && (!state.plugins_installed_only || installed(&plugin.name).is_some())
        && terms.iter().all(|t| plugin.name.to_lowercase().contains(t) || plugin.description.to_lowercase().contains(t))).collect();
    let show_reliquary = stock
        && state.plugin_category.as_deref().is_none_or(|category| category == "Memory")
        && terms.iter().all(|term| "reliquary stock memory plugin".contains(term));
    let mut col = column![
        search_bar("Search plugins…", &state.search, p, pick_list(options, selected, |f| pressed(Action::PluginCategory(f))).text_size(12).padding([4, 8]).into()),
        row![text(format!("{} plugins · {} installed · Agent Plugins packages run here; Python plugins run in the built-in Python.", fmt_count(rows.len() + usize::from(show_reliquary)), rows.iter().filter(|plugin| installed(&plugin.name).is_some()).count() + usize::from(show_reliquary))).size(12).color(p.muted).width(Fill),
            toggler(state.plugins_installed_only).label("Installed only").text_size(12).size(16).on_toggle(|v| pressed(Action::PluginsInstalledOnly(v)))].align_y(Alignment::Center),
    ].spacing(14);
    col = col.push(update_line(app, p));
    if let Some(error) = &state.error { col = col.push(text(error.clone()).size(12).color(Color::from_rgb8(0xd1, 0x43, 0x43))); }
    else if let Some(notice) = &state.notice { col = col.push(text(notice.clone()).size(12).color(p.muted)); }
    if show_reliquary {
        let details = column![
            text("Reliquary").size(14).font(ui::medium()),
            text("Stock memory plugin for this profile’s General and project memories.").size(12).color(p.muted),
        ].spacing(4).width(Fill);
        col = col.push(container(row![
            details,
            button(text("Configure").size(12)).style(ui::quiet_button)
                .on_press(Message::SettingsView(super::settings::View::Memory)),
        ].spacing(12).align_y(Alignment::Center)).padding(14).style(move |_| ui::panel(p.card, 8.0, None)));
    }
    if !state.gateway_plugins.is_empty() {
        let mut statuses=column![text("Plugin runtime status").size(13).font(ui::medium())].spacing(6);
        for plugin in &state.gateway_plugins {
            let title=plugin["title"].as_str().or(plugin["id"].as_str()).unwrap_or("Plugin");
            let issue=plugin["issue"].as_str();
            let unsupported=plugin["unsupported"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            let conflicts=plugin["conflicts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            let detail=issue.map(str::to_owned).or_else(||(!unsupported.is_empty()).then(||format!("Unsupported: {unsupported}"))).or_else(||(!conflicts.is_empty()).then(||format!("Command conflicts: {conflicts}"))).unwrap_or_else(||"Ready".into());
            statuses=statuses.push(row![text(title.to_owned()).size(12).width(180),text(detail).size(12).color(if issue.is_some(){Color::from_rgb8(0xd1,0x43,0x43)}else{p.muted})].spacing(10));
            for contribution in plugin["contributions"].as_array().into_iter().flatten() {
                let Some(key) = contribution["key"].as_str() else { continue };
                let boundary = match contribution["activation"].as_str() {
                    Some("now") => "Active now",
                    Some("reload") => "Applies on plugin reload",
                    Some("next_session") => "Applies to new chats",
                    _ => continue,
                };
                let kind = contribution["kind"].as_str().unwrap_or("contribution").replace('_', " ");
                statuses = statuses.push(row![
                    text(format!("{kind} · {key}")).size(11).width(180),
                    text(boundary).size(11).color(p.muted),
                ].spacing(10));
            }
        }
        col=col.push(container(statuses).padding(14).width(Fill).style(move |_|ui::panel(p.card,8.0,Some(p.border))));
    }
    if !state.plugin_pages.is_empty() {
        let mut list = column![text("Plugin pages").size(13).font(ui::medium())].spacing(6);
        for page in &state.plugin_pages {
            list = list.push(row![text(page.id.clone()).size(12).width(Fill),
                button(text("Open").size(12)).style(ui::quiet_button).on_press(Message::OpenPluginPage(page.clone()))].align_y(Alignment::Center));
        }
        col = col.push(container(list).padding(14).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))));
    }
    if let Some(review) = &state.plugin_review { col = col.push(plugin_review(app, review)); }
    if let Some(name) = &state.plugin_detail { col = col.push(plugin_detail(app, name)); }
    let mut grid = column![].spacing(12);
    for chunk in rows.iter().take(state.limit).collect::<Vec<_>>().chunks(3) {
        let mut line = row![].spacing(12);
        for plugin in chunk {
            let busy = state.plugin_busy.contains(&plugin.name);
            let control: Element<'_, Message> = match installed(&plugin.name) {
                Some(record) => row![
                    toggler(record.enabled).size(14).on_toggle({ let n = plugin.name.clone(); move |v| pressed(Action::PluginEnable(n.clone(), v)) }),
                    button(text("Remove").size(11)).padding([2, 6]).style(ui::quiet_button).on_press(pressed(Action::PluginRemove(plugin.name.clone()))),
                ].spacing(4).align_y(Alignment::Center).into(),
                None if busy => text("Installing…").size(11).color(p.muted).into(),
                None if plugin.entry.sha.is_empty() => Space::new().into(),
                None => button(row![ui::icon("add", 11, p.foreground), text("Install").size(11)].spacing(3).align_y(Alignment::Center)).padding([2, 7])
                    .style(ui::quiet_button).on_press(pressed(Action::PluginReview(plugin.name.clone()))).into(),
            };
            let body = column![
                row![container(text(plugin.category.clone()).size(10).color(p.muted)).padding([2, 6]).style(move |_| ui::panel(p.secondary, 4.0, None)), Space::new().width(Fill), control].align_y(Alignment::Center),
                // Fixed slots keep every card in a row the same height: two lines of title,
                // three of description.
                text(display(plugin)).size(14).font(ui::medium()).height(Length::Fixed(38.0)),
                text(clip(&plugin.description, 100)).size(12).color(p.muted).height(Length::Fixed(48.0)),
            ].spacing(7);
            let open = if installed(&plugin.name).is_some() { Some(pressed(Action::PluginOpen(plugin.name.clone()))) } else { (!plugin.url.is_empty()).then(|| Message::Link(plugin.url.clone())) };
            line = line.push(button(body).padding(14).width(Fill).on_press_maybe(open)
                .style(move |_, status| button::Style { background: Some(p.card.into()), text_color: p.foreground,
                    border: Border { radius: 10.0.into(), width: 1.0, color: if status == button::Status::Hovered { Color { a: 0.5, ..p.accent } } else { p.border } }, ..Default::default() }));
        }
        for _ in chunk.len()..3 { line = line.push(Space::new().width(Fill)); }
        grid = grid.push(line);
    }
    col = col.push(grid);
    if rows.len() > state.limit { col = col.push(container(button(text("More").size(12)).on_press(pressed(Action::More)).style(ui::quiet_button)).center_x(Fill)); }
    col.into()
}

fn can_discover(state: &State) -> bool {
    !state.busy && !state.url.is_empty() && state.url == state.saved_url && state.token.is_empty()
}

fn connectors(app: &Hermes) -> Element<'_, Message> {
    let state = &app.capabilities; let p = ui::palette(app.dark);
    let configured = app.library.is_some() && !state.url.is_empty();
    let token_hint = if state.has_token { "Saved token · enter a replacement" } else { "Bearer token (optional)" };
    let input = |placeholder: &str, value: &str| text_input(placeholder, value).size(13).padding([7, 10]);
    let mut card = column![
        row![ui::icon("plug", 16, p.accent), column![text("MCP server").size(15).font(ui::medium()),
            text("Connect a Streamable HTTP MCP server for this profile.").size(12).color(p.muted)].spacing(2)].spacing(10),
        input("https://example.com/mcp", &state.url).on_input(|s| pressed(Action::Url(s))),
        input(token_hint, &state.token).secure(true).on_input(|s| pressed(Action::Token(s))),
        row![toggler(app.profile_settings.saved.external_memory_connector).size(15)
            .on_toggle(|on| pressed(Action::Toolset("external_memory_connector", on))),
            column![text("Use as external memory provider").size(13),
                text("Offer this server’s tools only when External (MCP) is selected in Memory & Context.").size(12).color(p.muted)
            ].spacing(2)].spacing(8).align_y(Alignment::Center),
        row![button(text("Save").size(12)).padding([5, 12]).on_press(pressed(Action::Save(false))),
            button(text("Discover tools").size(12)).padding([5, 12]).on_press_maybe((configured && can_discover(state)).then_some(pressed(Action::DiscoverTools))),
            Space::new().width(Fill),
            button(text("Disconnect").size(12)).padding([5, 12]).style(ui::quiet_button).on_press_maybe(configured.then_some(pressed(Action::Save(true))))].spacing(8),
    ].spacing(12);
    if state.environment && configured { card = card.push(text("Using the endpoint from HERMES_RUST_MCP_URL.").size(12).color(p.muted)); }
    if state.busy { card = card.push(text("Discovering tools…").size(12).color(p.muted)); }
    if !state.tools.is_empty() {
        let mut list = column![text(format!("{} tools", state.tools.len())).size(12).color(p.muted)].spacing(4);
        for name in &state.tools { list = list.push(row![ui::icon("tools", 12, p.muted), text(name.as_str()).size(13)].spacing(6)); }
        card = card.push(list);
    }
    let enabled = app.profile_settings.saved.mcp_tools;
    column![container(card).padding(18).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))),
        row![toggler(enabled).size(15).on_toggle(|on| pressed(Action::Toolset("mcp_tools", on))), text("Offer MCP tools to Hermes").size(13)].spacing(8).align_y(Alignment::Center),
    ].spacing(14).into()
}

const TOOLSETS: [(&str, &str, &str); 7] = [
    ("clock_tools", "System clock", "Read the local date and time."),
    ("file_tools", "Files", "List, search, read and write files in the open project."),
    ("skill_tools", "Skills", "Discover and read installed skills."),
    ("memory_tool", "Memory", "Use the selected provider’s memory tools."),
    ("web_tools", "Web research", "Search the configured provider and read public pages."),
    ("media_tools", "Media", "Ask about images and PDFs, generate images and speech."),
    ("mcp_tools", "MCP", "Tools from the connected MCP server."),
];

fn toolsets(app: &Hermes) -> Element<'_, Message> {
    let p = ui::palette(app.dark); let saved = &app.profile_settings.saved;
    let mut specs = tools::tool_specs();
    specs.extend(hermes_engine::media_tools::TOOLS.iter().filter_map(|name| hermes_engine::media_tools::spec(name)));
    let mut col = column![text("Switch a toolset off to stop Hermes from requesting its tools. Changes apply to the next message.").size(12).color(p.muted)].spacing(12);
    for (key, title, blurb) in TOOLSETS {
        let on = serde_json::to_value(saved).ok().and_then(|v| v[key].as_bool()).unwrap_or(false);
        let members: Vec<String> = specs.iter().filter_map(|s| s["function"]["name"].as_str()).filter(|name| {
            let mut probe = serde_json::to_value(saved).unwrap_or_default();
            for (k, _, _) in TOOLSETS { probe[k] = json!(k == key); }
            serde_json::from_value::<ProfileSettings>(probe).is_ok_and(|s| s.tool_enabled(name))
        }).map(str::to_owned).collect();
        let tools_line = if members.is_empty() { String::new() } else { members.join(" · ") };
        col = col.push(container(row![
            column![text(title).size(14).font(ui::medium()), text(blurb).size(12).color(p.muted), text(tools_line).size(11).color(p.muted).font(iced::Font::MONOSPACE)].spacing(3).width(Fill),
            toggler(on).size(16).on_toggle(move |v| pressed(Action::Toolset(key, v))),
        ].align_y(Alignment::Center)).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    }
    #[cfg(feature = "warlock")]
    {
        let state = &app.capabilities;
        let enabled = saved.warlock.as_ref().is_some_and(|config| config.enabled);
        let mut warlock = column![
            row![
                column![text("Warlock").size(14).font(ui::medium()),
                    text("Repository indexing, graph queries, and architecture policy").size(12).color(p.muted)].width(Fill),
                toggler(enabled).size(16).on_toggle(|on| pressed(Action::WarlockEnable(on))),
            ].align_y(Alignment::Center),
            row![
                toggler(saved.warlock.as_ref().is_some_and(|config| config.use_mcp))
                    .size(15).on_toggle(|on| pressed(Action::WarlockUseMcp(on))),
                text("Use MCP for Warlock").size(13),
            ].spacing(8).align_y(Alignment::Center),
            row![
                text_input("Absolute path to Warlock bundle", &state.warlock_bundle)
                    .on_input(|value| pressed(Action::WarlockBundle(value))).size(13).padding([7, 10]).width(Fill),
                button(text("Save bundle").size(13)).on_press(pressed(Action::WarlockSaveBundle)),
                button(text(if state.warlock_manual { "Hide manual" } else { "Manual" }).size(13))
                    .on_press(pressed(Action::WarlockManual)),
            ].spacing(8).align_y(Alignment::Center),
        ].spacing(8);
        if state.warlock_manual {
            let manual = hermes_engine::warlock_help(&json!({"topic":"manual"}));
            warlock = warlock.push(text(manual["text"].as_str().unwrap_or_default().to_owned()).size(13));
        }
        col = col.push(container(warlock).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    }
    col.into()
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    fn row(name: &str, sha: char, description: &str) -> Plugin {
        let entry = hermes_engine::plugins::CatalogEntry {
            name: name.into(), title: format!("{name} title"), repo: "https://github.com/example/plugin".into(),
            sha: sha.to_string().repeat(40), subdir: String::new(),
        };
        Plugin { name: name.into(), description: description.into(), category: "tools".into(), url: String::new(), platforms: vec![], entry }
    }

    #[test]
    fn a_confirmed_review_installs_only_the_revision_that_was_shown() {
        let reviewed = row("kit", 'a', "");
        let same = [row("kit", 'a', "")];
        assert_eq!(recheck(&same, &reviewed), Recheck::Reviewed(&same[0]));
        let moved = [row("kit", 'b', "")];
        assert_eq!(recheck(&moved, &reviewed), Recheck::Moved(&moved[0]), "a refresh during confirmation goes back to review");
        let mut disclosure = same.clone();
        disclosure[0].description = "A new disclosure for the same revision.".into();
        assert_eq!(recheck(&disclosure, &reviewed), Recheck::Moved(&disclosure[0]));
        assert_eq!(recheck(&[row("other", 'a', "")], &reviewed), Recheck::Withdrawn);
    }

    #[test]
    fn an_installed_plugin_reviews_its_update_and_sign_in_results_settle() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let mut newer = row("kit", 'b', "Kit");
            newer.platforms = vec!["windows".into()];
            app.capabilities.plugin_catalog = vec![newer, row("fresh", 'c', "Fresh")];
            app.capabilities.plugins_installed = vec![hermes_engine::plugins::Installed {
                name: "kit".into(), title: "Kit".into(), sha: 'a'.to_string().repeat(40), enabled: true, ..Default::default()
            }];

            // The detail panel's Update opens the review, which names it an update.
            let pressed_update = crate::interaction_tests::click_label(plugin_detail(&app, "kit"), "Update");
            assert!(matches!(pressed_update.as_slice(), [Message::Capability(Action::PluginReview(name))] if name == "kit"), "{pressed_update:?}");
            let _ = update(&mut app, Action::PluginReview("kit".into()));
            let reviewed = crate::interaction_tests::element_texts(plugin_review(&app, app.capabilities.plugin_review.as_ref().unwrap()));
            assert!(reviewed.iter().any(|line| line == "Check compatibility"));
            assert!(reviewed.iter().any(|line| line == "Runs on windows"));
            assert_eq!(review_install_label(&app.capabilities, &app.capabilities.plugin_review.as_ref().unwrap().plugin), "Update to this revision");
            let _ = update(&mut app, Action::PluginReview("fresh".into()));
            let install = crate::interaction_tests::element_texts(plugin_review(&app, app.capabilities.plugin_review.as_ref().unwrap()));
            assert!(install.iter().any(|line| line == "Check compatibility"));
            assert_eq!(review_install_label(&app.capabilities, &app.capabilities.plugin_review.as_ref().unwrap().plugin), "Install this revision");
            assert!(install.iter().all(|line| !line.starts_with("Runs on")), "a plugin for every system names none");

            app.capabilities.plugin_busy.insert("kit".into());
            let _ = update(&mut app, Action::PluginSignedIn("kit".into(), Ok(2)));
            assert!(app.capabilities.plugin_busy.is_empty());
            assert_eq!(app.capabilities.notice.as_deref(), Some("Signed in to 2 servers."));
        });
    }

    #[test]
    fn install_shows_the_whole_disclosure_and_starts_nothing_until_confirmed() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let disclosure = format!("{} Reviewer note: it reads your clipboard and runs only on Windows.", "A pet that lives on the desktop. ".repeat(6));
            assert!(disclosure.chars().count() > 100, "longer than the card preview");
            app.capabilities.plugin_catalog = vec![row("fixture-pet", 'c', &disclosure)];

            let _ = update(&mut app, Action::PluginReview("fixture-pet".into()));
            let id = app.capabilities.plugin_review.as_ref().unwrap().id;
            assert_eq!(app.capabilities.plugin_review.as_ref().unwrap().plugin.entry.sha, 'c'.to_string().repeat(40));
            assert!(app.capabilities.plugin_busy.is_empty(), "reviewing installs nothing");
            let shown = crate::interaction_tests::element_texts(plugins(&app));
            assert!(shown.iter().any(|line| line == &disclosure), "the full description is shown");
            assert!(shown.iter().any(|line| line == &format!("Revision {}", 'c'.to_string().repeat(40))));

            let _ = update(&mut app, Action::PluginReviewCancel);
            assert!(app.capabilities.plugin_review.is_none());
            assert!(app.capabilities.plugin_busy.is_empty(), "cancelling installs nothing");

            // The fixture row is not in this profile's catalog on disk: confirming finds it withdrawn.
            let _ = update(&mut app, Action::PluginReview("fixture-pet".into()));
            let active = app.capabilities.plugin_review.as_ref().unwrap().id;
            let _ = update(&mut app, Action::PluginCheckCompatibility);
            let _ = update(&mut app, Action::PluginCompatibilityChecked(id, Err("Canceled review".into())));
            assert!(matches!(app.capabilities.plugin_review.as_ref().unwrap().check, Compatibility::Checking));
            let _ = update(&mut app, Action::PluginCompatibilityChecked(active, Err("Composer buttons are unavailable in Mercury.".into())));
            let shown = crate::interaction_tests::element_texts(plugins(&app));
            assert!(shown.iter().any(|line| line == "Composer buttons are unavailable in Mercury."));
            assert!(shown.iter().all(|line| line != "Install this revision"));

            // A concurrent operation for this plugin leaves the current review available.
            app.capabilities.plugin_busy.insert("fixture-pet".into());
            let _ = update(&mut app, Action::PluginConfirm(active));
            assert_eq!(app.capabilities.plugin_review.as_ref().unwrap().id, active);
            app.capabilities.plugin_busy.remove("fixture-pet");
            let _ = update(&mut app, Action::PluginConfirm(active));
            assert!(app.capabilities.plugin_review.is_none());
            assert!(app.capabilities.plugin_busy.is_empty(), "a withdrawn revision is not installed");
            assert!(app.capabilities.error.as_deref().is_some_and(|error| error.contains("no longer offered")));
        });
    }

    #[test]
    fn plugin_runtime_view_describes_each_activation_boundary() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            app.capabilities.gateway_plugins = vec![json!({
                "id":"fixture", "title":"Fixture",
                "contributions":[
                    {"kind":"command","key":"inspect","activation":"now"},
                    {"kind":"provider","key":"route","activation":"reload"},
                    {"kind":"context_reference","key":"guide","activation":"next_session"},
                    {"kind":"tool","key":"unknown-fixture","activation":"unexpected"},
                ],
            })];
            let rows = crate::interaction_tests::element_texts(plugins(&app));
            assert!(rows.iter().any(|row| row == "Active now"));
            assert!(rows.iter().any(|row| row == "Applies on plugin reload"));
            assert!(rows.iter().any(|row| row == "Applies to new chats"));
            assert!(rows.iter().any(|row| row == "context reference · guide"));
            assert!(rows.iter().all(|row| !row.contains("unknown-fixture")));
        });
    }
    #[test]
    fn name_sort_opens_the_full_skill_catalog() {
        let state = State { sort:Sort::Name, ..Default::default() };
        assert!(narrowed(&state));
        assert_eq!(filtered(&state).len(), skill_catalog::entries().len());
    }

    #[test]
    fn discovery_requires_the_visible_connector_to_match_saved_settings() {
        let mut state = State { url:"https://example.test/new".into(), saved_url:"https://example.test/old".into(), ..Default::default() };
        assert!(!can_discover(&state));
        state.url.clone_from(&state.saved_url);
        state.token = "replacement".into();
        assert!(!can_discover(&state));
        state.token.clear();
        assert!(can_discover(&state));
    }

    #[test]
    fn plugin_settings_form_validates_saves_and_clears_secrets() {
        use hermes_engine::plugins::{Field, SecretState, config, secret_states};

        // Cover every placeholder state branch.
        let secret_field = Field { key: "api_key".into(), kind: "str".into(), description: String::new(), default: String::new(), secret: true };
        let plain_field = Field { key: "retries".into(), kind: "int".into(), description: String::new(), default: "3".into(), secret: false };
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Saved), true), "will clear on save");
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Unreadable), false), "saved (unreadable) · paste to replace");
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Saved), false), "saved · paste to replace");
        assert_eq!(plugin_field_placeholder(&secret_field, Some(SecretState::Unset), false), "str");
        assert_eq!(plugin_field_placeholder(&plain_field, None, true), "3");

        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let profile = app.library.as_ref().unwrap().create_profile("work").unwrap();
            app.library = Some(hermes_library::Library::open(&profile.path).unwrap());
            let root = app.library.as_ref().unwrap().root().to_owned();
            std::fs::write(root.join(".sealed-in-tests"), "").unwrap();
            let package = root.join("plugins").join("kit");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(
                package.join("plugin.json"),
                r#"{"name":"kit","extensions":{"com.nousresearch.hermes":{"config_schema":{"api_key":{"type":"str","secret":true},"tags":{"type":"list"},"retries":{"type":"int","default":2}}}}}"#,
            ).unwrap();

            // Open loads defaults and keeps secrets blank.
            let _ = update(&mut app, Action::PluginOpen("kit".into()));
            assert_eq!(app.capabilities.plugin_detail.as_deref(), Some("kit"));
            assert_eq!(app.capabilities.plugin_form["retries"], "2");
            assert_eq!(app.capabilities.plugin_form["api_key"], "");

            // Invalid list edit fails before saving.
            let _ = update(&mut app, Action::PluginField("tags".into(), "[broken".into()));
            let _ = update(&mut app, Action::PluginSaveConfig);
            assert!(app.capabilities.error.as_deref().is_some_and(|e| e.contains("tags")));
            assert!(!root.join("plugin-data/kit/config.json").exists());

            // Valid typed values + secret save cleanly, clearing secret input buffer.
            let _ = update(&mut app, Action::PluginField("tags".into(), r#"["a"]"#.into()));
            let _ = update(&mut app, Action::PluginField("api_key".into(), "s3cr3t".into()));
            let _ = update(&mut app, Action::PluginSaveConfig);
            assert!(app.capabilities.error.is_none());
            assert_eq!(app.capabilities.plugin_form["api_key"], "");
            assert_eq!(config(&root, "kit")["tags"], json!(["a"]));
            assert_eq!(config(&root, "kit")["retries"], json!(2));
            assert_eq!(secret_states(&root, "kit")["api_key"], SecretState::Saved);

            // Toggle Clear on, then Undo off; typing cancels Clear; Clear + Save removes secret.
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            assert!(app.capabilities.plugin_clear_secrets.contains("api_key"));
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            assert!(!app.capabilities.plugin_clear_secrets.contains("api_key"));
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            let _ = update(&mut app, Action::PluginField("api_key".into(), "new".into()));
            assert!(!app.capabilities.plugin_clear_secrets.contains("api_key"));
            let _ = update(&mut app, Action::PluginClearSecret("api_key".into()));
            assert_eq!(app.capabilities.plugin_form["api_key"], "");
            let _ = update(&mut app, Action::PluginSaveConfig);
            assert_eq!(secret_states(&root, "kit")["api_key"], SecretState::Unset);

            // Close resets detail, form, and pending clears.
            let _ = update(&mut app, Action::PluginClose);
            assert!(app.capabilities.plugin_detail.is_none());
            assert!(app.capabilities.plugin_form.is_empty());
            assert!(app.capabilities.plugin_clear_secrets.is_empty());
        });
    }
}

#[cfg(all(test, feature = "warlock"))]
mod warlock_tests {
    use super::*;

    #[test]
    fn controls_apply_only_their_field_to_current_profile_settings() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let _ = open(&mut app);
            let bundle = root.join("warlock-bundle");
            let presets = root.join("allowed-consumers.json");
            let executable = root.join("warlock-mcp");
            let externally_saved = ProfileSettings::update_warlock(&root, |config| {
                config.bundle = Some(root.join("old-bundle"));
                config.consumer_presets = Some(presets.clone());
                config.mcp_executable = Some(executable.clone());
                config.embedding_endpoint = Some("http://127.0.0.1:8000/v1".into());
            }).unwrap();
            assert_ne!(app.profile_settings.saved.warlock, externally_saved.warlock);

            let _ = update(&mut app, Action::WarlockEnable(true));
            assert!(ProfileSettings::load(&root).unwrap().warlock.unwrap().enabled);
            let _ = update(&mut app, Action::WarlockUseMcp(true));
            assert!(ProfileSettings::load(&root).unwrap().warlock.unwrap().use_mcp);
            let _ = update(&mut app, Action::WarlockBundle(format!(" {} ", bundle.display())));
            let _ = update(&mut app, Action::WarlockSaveBundle);
            let saved = ProfileSettings::load(&root).unwrap().warlock.unwrap();
            assert_eq!(saved.bundle, Some(bundle));
            assert_eq!(saved.consumer_presets, Some(presets));
            assert_eq!(saved.mcp_executable, Some(executable));
            assert_eq!(saved.embedding_endpoint.as_deref(), Some("http://127.0.0.1:8000/v1"));
            assert_eq!(app.profile_settings.saved.warlock, Some(saved));

            let _ = update(&mut app, Action::WarlockBundle(String::new()));
            let _ = update(&mut app, Action::WarlockSaveBundle);
            assert!(ProfileSettings::load(&root).unwrap().warlock.unwrap().bundle.is_none());
            let _ = update(&mut app, Action::WarlockManual);
            assert!(app.capabilities.warlock_manual);
            let _ = update(&mut app, Action::WarlockManual);
            assert!(!app.capabilities.warlock_manual);
        });
    }
}
