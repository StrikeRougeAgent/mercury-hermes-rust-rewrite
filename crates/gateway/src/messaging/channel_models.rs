//! Native group and model selection scoped to one channel conversation.
use super::{
    DeliveryBody, DeliveryIntent, GatewayError, InvocationOutcome, ModelMenuButton, commands,
    runtime::Ingress,
    store::{self, PendingInput, Store},
};
use crate::{Config, Shared};
use anyhow::{Context, Result};
use mercury_engine::{
    ProviderKind,
    credentials::EndpointStore,
    models::{self, Model},
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

pub(super) const MENU_PREFIX: &str = "model-menu";
const PAGE: usize = 16;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Selection {
    pub model: String,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    endpoint: Option<String>,
    #[serde(default)]
    scope: Option<String>,
}

impl Selection {
    pub(super) fn legacy(model: String) -> Self {
        Self {
            model,
            ..Default::default()
        }
    }

    /// Resolve a saved selection only against the same endpoint and credentials.
    pub(super) fn provider(&self, owner: &Shared) -> Option<Config> {
        self.provider_for(owner.library.root(), &owner.provider())
    }

    /// The same resolution for a caller that already holds the profile root and provider.
    pub(super) fn provider_for(&self, root: &Path, profile: &Config) -> Option<Config> {
        let config = match &self.endpoint {
            Some(id) => EndpointStore::open(&root.join("providers"))
                .ok()?
                .config(id)
                .ok()?,
            None => profile.clone(),
        };
        self.scope
            .as_ref()
            .is_none_or(|scope| endpoint_scope(&config).as_ref() == Some(scope))
            .then_some(config)
    }
}

fn endpoint_scope(config: &Config) -> Option<String> {
    store::key(
        "channel-cpa-endpoint",
        &(
            models::cliproxyapi_endpoint_key(config)?,
            models::cliproxyapi_scope(config)?,
        ),
    )
    .ok()
}

struct Endpoint {
    id: String,
    label: String,
    config: Config,
}

fn endpoints(root: &Path, current: Config) -> Result<Vec<Endpoint>> {
    let mut entries = vec![Endpoint {
        id: "current".into(),
        label: if current.kind == ProviderKind::CliProxyApi {
            "CLIProxyAPI".into()
        } else if current.kind.is_commandcode() {
            "Command Code".into()
        } else {
            "Current provider".into()
        },
        config: current,
    }];
    let dir = root.join("providers");
    let vault = EndpointStore::open(&dir)?;
    let mut scopes: HashSet<_> = endpoint_scope(&entries[0].config).into_iter().collect();
    for profile in vault
        .list()?
        .into_iter()
        .filter(|profile| profile.kind == ProviderKind::CliProxyApi)
    {
        if profile.id == "current" || !valid_word(&profile.id) {
            continue;
        }
        if let Ok(config) = vault.config(&profile.id)
            && let Some(scope) = endpoint_scope(&config)
        {
            let label: String = profile
                .name
                .chars()
                .filter(|ch| !ch.is_control())
                .take(80)
                .collect();
            let label = if config.contains_credential(&label) {
                "Saved CLIProxyAPI endpoint".into()
            } else {
                label
            };
            if scopes.insert(scope.clone()) {
                entries.push(Endpoint {
                    id: profile.id,
                    label,
                    config,
                });
            } else if endpoint_scope(&entries[0].config).as_ref() == Some(&scope)
                && entries[0].label == "CLIProxyAPI"
            {
                entries[0].label = label;
            }
        }
    }
    Ok(entries)
}

struct Menu {
    text: String,
    buttons: Vec<ModelMenuButton>,
    selected: Option<Selection>,
}

impl Menu {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            buttons: Vec::new(),
            selected: None,
        }
    }

    fn button(&mut self, label: impl Into<String>, args: impl Into<String>) {
        self.buttons.push(ModelMenuButton {
            label: label.into(),
            args: args.into(),
        });
    }

    fn page(&mut self, items: Vec<ModelMenuButton>, index: usize, command: &str) {
        let last = items.len().saturating_sub(1) / PAGE;
        let index = index.min(last);
        self.buttons
            .extend(items.into_iter().skip(index * PAGE).take(PAGE));
        if index > 0 {
            self.button("Previous page", format!("{command} {}", index - 1));
        }
        if index < last {
            self.button("Next page", format!("{command} {}", index + 1));
        }
    }

    fn warning(&mut self) {
        self.text
            .push_str("\nCould not refresh the catalog. Showing the last available choices.");
    }
}

const HELP: &str =
    "Use /model to browse, /model --refresh to reload, or /model <model ID> [--provider <name>] [--global] to select a model.";

fn valid_word(word: &str) -> bool {
    super::runtime::valid_id(word)
        && !word.chars().any(char::is_whitespace)
        && !word.starts_with('-')
}

async fn listing(config: &Config, refresh: bool) -> (Option<Vec<Model>>, bool) {
    match models::list_catalog(config.clone(), refresh).await {
        Ok(models) => (Some(models), false),
        Err(_) => {
            let config = config.clone();
            let models = tokio::task::spawn_blocking(move || models::cached_catalog(&config))
                .await
                .ok()
                .flatten();
            (models, true)
        }
    }
}

async fn open_menu(root: &Path, current: Config, args: &str) -> Result<Menu> {
    let words: Vec<_> = args.split_whitespace().collect();
    let (verb, refresh) = match words.split_last() {
        Some((&"--refresh", rest)) => (rest, true),
        _ => (words.as_slice(), false),
    };
    let config = current.clone();
    let root = root.to_owned();
    let instances = tokio::task::spawn_blocking(move || endpoints(&root, config)).await??;
    let page = |word: Option<&&str>| word.map_or(Some(0), |page| page.parse::<usize>().ok());
    let (named, group, from, select) = match verb {
        [] if instances.len() == 1 => ("current", None, 0, None),
        [] | ["endpoints", _] => {
            let Some(index) = page(verb.get(1)) else {
                return Ok(Menu::text(HELP));
            };
            let mut menu = Menu::text("Select a model endpoint");
            if refresh && verb.is_empty() && listing(&current, true).await.1 {
                menu.warning();
            }
            let buttons = instances
                .iter()
                .map(|entry| ModelMenuButton {
                    label: entry.label.clone(),
                    args: format!("show {}", entry.id),
                })
                .collect();
            menu.page(buttons, index, "endpoints");
            if refresh {
                // The current provider is already refreshed. Reload saved endpoints when opened.
                for button in &mut menu.buttons {
                    if button.args != "show current" {
                        button.args.push_str(" --refresh");
                    }
                }
            }
            return Ok(menu);
        }
        ["show", id, tail @ ..] if tail.len() <= 2 => {
            let Some(index) = page(tail.get(1)) else {
                return Ok(Menu::text(HELP));
            };
            (*id, tail.first().copied(), index, None)
        }
        ["use", id, group, model] if !refresh => (*id, Some(*group), 0, Some(*model)),
        [model] if !refresh && valid_word(model) => ("current", Some("-"), 0, Some(*model)),
        _ => return Ok(Menu::text(HELP)),
    };
    let Some(endpoint) = instances.iter().find(|entry| entry.id == named) else {
        return Ok(Menu::text(
            "This model endpoint is unavailable. Open /model again.",
        ));
    };
    let group = group.filter(|group| *group != "--groups");
    let (catalog, stale) = listing(&endpoint.config, refresh).await;
    let has_catalog = catalog.is_some();
    let mut catalog = catalog.unwrap_or_default();
    catalog
        .retain(|model| valid_word(&model.id) && !endpoint.config.contains_credential(&model.id));
    let mut groups = BTreeMap::new();
    for model in &catalog {
        for group in &model.provider_groups {
            groups.entry(group.as_str()).or_insert_with(|| {
                endpoint
                    .config
                    .cliproxyapi
                    .as_ref()
                    .map(|settings| settings.group_label(group))
                    .filter(|label| !endpoint.config.contains_credential(label))
                    .unwrap_or_else(|| models::provider_group_label(group))
            });
        }
    }
    if group.is_none() && !groups.is_empty() {
        let mut menu = Menu::text(format!("Select a provider group on {}", endpoint.label));
        if stale {
            menu.warning();
        }
        menu.button("All available models", format!("show {} -", endpoint.id));
        let buttons = groups
            .into_iter()
            .map(|(id, label)| ModelMenuButton {
                label: label.to_owned(),
                args: format!("show {} {id}", endpoint.id),
            })
            .collect();
        menu.page(buttons, from, &format!("show {} --groups", endpoint.id));
        if instances.len() > 1 {
            menu.button("Back to endpoints", "");
        }
        return Ok(menu);
    }

    let group = group.filter(|id| *id != "-");
    let allowed = |model: &Model| {
        group.map_or(!model.group_only, |group| {
            model.provider_groups.iter().any(|id| id == group)
        })
    };
    let default = group.is_none()
        && !has_catalog
        && valid_word(&endpoint.config.model)
        && !endpoint.config.contains_credential(&endpoint.config.model);
    if let Some(selected) = select {
        if !catalog
            .iter()
            .any(|model| model.id == selected && allowed(model))
            && !(default && endpoint.config.model == selected)
        {
            return Ok(Menu::text(
                "This model is unavailable for that endpoint and group. Open /model again.",
            ));
        }
        let mut menu = Menu::text(format!("Model set to {selected}"));
        menu.selected = Some(Selection {
            model: selected.to_owned(),
            group: group.map(str::to_owned),
            endpoint: (endpoint.id != "current").then(|| endpoint.id.clone()),
            scope: endpoint_scope(&endpoint.config),
        });
        return Ok(menu);
    }

    let group_label = group.and_then(|id| groups.get(id));
    let title = group_label.map_or_else(
        || format!("Select a model on {}", endpoint.label),
        |label| format!("Select a model in {label} on {}", endpoint.label),
    );
    let mut menu = Menu::text(title);
    if stale {
        menu.warning();
    }
    let group = group.unwrap_or("-");
    let button = |id: &str| ModelMenuButton {
        label: id.to_owned(),
        args: format!("use {} {group} {id}", endpoint.id),
    };
    let items: Vec<_> = std::iter::once(&endpoint.config.model)
        .filter(|_| default)
        .map(|model| button(model))
        .chain(
            catalog
                .iter()
                .filter(|model| allowed(model))
                .map(|model| button(&model.id)),
        )
        .collect();
    if items.is_empty() {
        menu.text.push_str("\nNo matching models.");
    }
    menu.page(items, from, &format!("show {} {group}", endpoint.id));
    if !groups.is_empty() {
        menu.button("Back to provider groups", format!("show {}", endpoint.id));
    }
    if instances.len() > 1 {
        menu.button("Back to endpoints", "");
    }
    Ok(menu)
}

pub(super) async fn apply(
    owner: &Shared,
    scope: &Ingress,
    work: &PendingInput,
    args: &str,
) -> Result<(), GatewayError> {
    use super::runtime::db;
    let allowed = |state: &super::runtime::State| {
        let permitted = scope
            .route_event(&state.policy, &work.event)?
            .is_ok_and(|route| route.id == work.route.id)
            && scope.authorize_operator(&state.policy, &work.event.room, &work.event.sender)?;
        Ok::<_, GatewayError>(permitted.then(|| state.policy.turn_policy(&work.event.room).model))
    };
    let access = scope.checked(true, |state| Ok((state.revision, allowed(state)?)))?;
    let mut words: Vec<_> = args.split_whitespace().collect();
    let global = words.contains(&"--global");
    words.retain(|word| *word != "--global");
    let current = owner.profile_model();
    let mut menu = match &access.1 {
        Some(Some(pinned)) => Menu::text(format!("This room uses the pinned model {pinned}.")),
        Some(None) => {
            let args = if let Some(index) = words.iter().position(|word| *word == "--provider") {
                let selector = words.get(index + 1).and_then(|provider| owner.select_model_provider(provider, true).ok());
                let model = words.iter().enumerate().find_map(|(at, word)| {
                    (at != index && at != index + 1 && valid_word(word)).then_some(*word)
                });
                match (selector, model, words.len()) {
                    (Some(route), Some(model), 3) => {
                        let name = route.endpoint.as_ref()
                            .filter(|endpoint| current.endpoint.as_ref() != Some(endpoint))
                            .and_then(|endpoint| endpoint.id.as_deref())
                            .unwrap_or("current");
                        format!("use {name} {} {model}", route.group.as_deref().unwrap_or("-"))
                    }
                    _ => "--invalid-provider".into(),
                }
            } else if let [model] = words.as_slice() && valid_word(model) && current.group.is_some() {
                format!("use current {} {model}", current.group.as_deref().unwrap_or("-"))
            } else {
                words.join(" ")
            };
            open_menu(owner.library.root(), current.config.clone(), &args).await
                .unwrap_or_else(|_| Menu::text("Could not load the profile's model endpoints."))
        }
        None => Menu::text("Model selection requires a channel operator."),
    };
    if let Some(selection) = &mut menu.selected && selection.endpoint.is_none() {
        selection.endpoint = current.endpoint.as_ref().and_then(|endpoint| endpoint.id.clone());
    }
    if global && words.is_empty() {
        menu = Menu::text("Supply a model with /model <model ID> --global.");
    }
    scope.checked(true, |state| {
        let current_access = allowed(state)?;
        let provider = scope.model_provider_scope()?;
        db(scope.store.write(|tx| {
            let committed = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM messaging_native_invocations WHERE connection=?1 AND event=?2)",
                params![work.route.connection, work.event.id], |row| row.get::<_, bool>(0)
            )?;
            if committed { return Ok(()); }
            let permitted = current_access.is_some() && access == (state.revision, current_access)
                && store::read_route(tx, &work.route.id)?.is_some_and(|route| {
                    !route.blocked && route.revision == work.route.revision
                });
            if permitted {
                if let Some(selection) = menu.selected {
                    if global {
                        let chosen = selection.provider(owner).context("The selected endpoint changed");
                        let saved = chosen.and_then(|mut config| {
                            config.model.clone_from(&selection.model);
                            let endpoint = selection.endpoint.as_ref().map(|id| {
                                crate::provider_catalog::ModelEndpoint::new(Some(id.clone()), &config)
                            }).transpose()?;
                            owner.save_profile_model(crate::provider_catalog::Selection {
                                endpoint, group: selection.group.clone(), config,
                            })
                        });
                        if let Err(error) = saved {
                            return finish_global_error(tx, work, &error.to_string());
                        }
                        menu.text.push_str(" for this profile");
                    }
                    commands::apply_model(tx, &work.route, &selection.model, &provider)?;
                    tx.execute("INSERT INTO messaging_route_model_choices(route,choice) VALUES (?1,?2)",
                        params![work.route.id, serde_json::to_string(&selection)?])?;
                }
                let intent = DeliveryIntent {
                    id: store::key(MENU_PREFIX, &(&work.route.connection, &work.event.id))?,
                    room: work.route.room.clone(),
                    reply_anchor: work.event.reply_anchor.clone(),
                    edit_target: None,
                    body: DeliveryBody::ModelMenu { text: menu.text, buttons: menu.buttons },
                };
                store::enqueue_reply(tx, &work.route, &work.event, &intent)?;
            }
            let outcome = if permitted { InvocationOutcome::Applied } else { InvocationOutcome::Forbidden };
            commands::record_invocation(tx, &work.route, &work.event.id, &work.event.sender.id, outcome)?;
            store::set_input(tx, &work.route, &work.event.id, "done", Some("command_complete"))
        }))
    })
}

fn finish_global_error(tx: &rusqlite::Transaction<'_>, work: &PendingInput, text: &str) -> Result<()> {
    let intent = DeliveryIntent {
        id: store::key(MENU_PREFIX, &(&work.route.connection, &work.event.id))?,
        room: work.route.room.clone(),
        reply_anchor: work.event.reply_anchor.clone(),
        edit_target: None,
        body: DeliveryBody::ModelMenu { text: text.to_owned(), buttons: vec![] },
    };
    store::enqueue_reply(tx, &work.route, &work.event, &intent)?;
    commands::record_invocation(tx, &work.route, &work.event.id, &work.event.sender.id, InvocationOutcome::Forbidden)?;
    store::set_input(tx, &work.route, &work.event.id, "done", Some("command_complete"))
}

/// The reason a saved `/model` pick no longer runs. The claim path sends it to the chat and
/// `view` reports it to a viewer, so both name the same failure.
pub(super) const ENDPOINT_CHANGED: &str =
    "The selected model endpoint changed. Ask a channel operator to reopen /model and select a model.";

/// What a channel conversation's next turn runs when its route overrides the profile default.
pub(super) struct Choice {
    model: String,
    endpoint: Option<String>,
    group: Option<String>,
    /// The endpoint config a saved pick still resolves to, absent when it does not.
    provider: Option<Config>,
    source: &'static str,
    available: bool,
}

/// Which saved choice wins, exactly as `advance` resolves it before claiming work: an
/// operator's pinned room model, else the chat's own `/model` pick. `resolved` is the
/// endpoint config that pick loads, or `None` when it no longer resolves.
pub(super) fn choice(
    pinned: Option<&str>,
    selected: Option<Selection>,
    resolved: Option<Config>,
) -> Option<Choice> {
    if let Some(model) = pinned {
        return Some(Choice {
            model: model.to_owned(),
            endpoint: None,
            group: None,
            provider: None,
            source: "pinned",
            available: true,
        });
    }
    let selected = selected?;
    Some(Choice {
        available: resolved.is_some(),
        model: selected.model,
        endpoint: selected.endpoint,
        group: selected.group,
        provider: resolved,
        source: "selected",
    })
}

/// The scope a route's `/model` pick was saved under: the profile provider it was chosen on.
pub(super) fn provider_scope(provider: &Config) -> Result<String, GatewayError> {
    super::runtime::db(store::key("channel-model-provider", &(
        provider.base_url.trim().trim_end_matches('/'),
        provider.api_key.trim(),
        provider.model.as_str(),
    )))
}

/// The model, provider and effort a messaging chat's next turn runs, for a viewer that only
/// opened the chat. This is the claim path's own resolution read back: no credentials are
/// resolved, no inference starts and nothing is written.
pub(super) fn view(store: &Store, root: &Path, profile: &Config, route: &str) -> Option<Value> {
    let stored = store.read(|db| Ok(store::read_route(db, route)?)).ok()??;
    let pinned = store
        .connection_setting(&stored.connection)
        .ok()
        .flatten()
        .and_then(|setting| setting.policy.turn_policy(&stored.room).model);
    let selected = match (&pinned, provider_scope(profile).ok()) {
        (None, Some(scope)) => store.route_model(route, &scope).ok().flatten(),
        _ => None,
    };
    let resolved = selected
        .as_ref()
        .and_then(|selection| selection.provider_for(root, profile));
    let choice = choice(pinned.as_deref(), selected, resolved)?;
    let mut value = json!({
        "model": choice.model,
        "source": choice.source,
        "available": choice.available,
    });
    if choice.available {
        let config = choice.provider.as_ref().unwrap_or(profile);
        value["provider"] =
            json!(crate::provider_name(config, choice.endpoint.as_deref(), choice.group.as_deref()));
        value["provider_kind"] = json!(config.kind);
        if let Some(group) = &choice.group {
            value["group"] = json!(group);
        }
    } else {
        value["reason"] = json!(ENDPOINT_CHANGED);
    }
    Some(value)
}

#[cfg(test)]
mod choice_tests {
    use super::super::{AccessPolicy, Room, RoomKind, RoomRules, TurnPolicy};
    use super::*;
    use rusqlite::params;
    use tempfile::TempDir;

    fn selection(model: &str, endpoint: Option<&str>, scope: Option<&str>) -> Selection {
        Selection {
            model: model.into(),
            group: Some("team".into()),
            endpoint: endpoint.map(str::to_owned),
            scope: scope.map(str::to_owned),
        }
    }

    #[test]
    fn a_pinned_room_model_wins_over_the_chats_own_pick() {
        let picked = selection("picked", None, None);
        let choice = choice(Some("pinned"), Some(picked), None).expect("a pinned room names a model");
        assert_eq!(choice.model, "pinned");
        assert_eq!(choice.source, "pinned");
        assert!(choice.available, "a pinned room model always runs");
        assert!(choice.provider.is_none(), "a pinned model runs on the session's own provider");
        assert!(choice.group.is_none() && choice.endpoint.is_none());
    }

    #[test]
    fn a_saved_pick_reports_the_endpoint_it_still_resolves() {
        let profile = Config { base_url: "http://127.0.0.1:9/v1".into(), ..Config::default() };
        let choice = choice(None, Some(selection("kimi-k3", Some("work"), None)), Some(profile.clone()))
            .expect("a saved pick names a model");
        assert_eq!(choice.model, "kimi-k3");
        assert_eq!(choice.source, "selected");
        assert!(choice.available);
        assert_eq!(choice.endpoint.as_deref(), Some("work"));
        assert_eq!(choice.group.as_deref(), Some("team"));
        assert_eq!(choice.provider.as_ref().map(|config| config.base_url.as_str()), Some(profile.base_url.as_str()));
    }

    #[test]
    fn a_pick_bound_to_an_endpoint_that_no_longer_loads_is_unavailable() {
        let choice = choice(None, Some(selection("kimi-k3", Some("work"), Some("scope"))), None)
            .expect("the saved pick still names a model");
        assert!(!choice.available, "an unloadable endpoint is reported, not silently replaced");
    }

    #[test]
    fn a_profile_bound_pick_still_resolves_the_profiles_provider() {
        let profile = Config { model: "profile-model".into(), ..Config::default() };
        let choice = choice(None, Some(selection("kimi-k3", None, None)), Some(profile.clone()))
            .expect("a profile-bound pick names a model");
        assert!(choice.available, "the profile's own provider always resolves");
        assert_eq!(choice.provider.as_ref().map(|config| config.model.as_str()), Some("profile-model"));
    }

    #[test]
    fn a_pick_saved_for_another_provider_is_not_resolved() {
        let profile = Config::default();
        let mut bound = Selection::legacy("kimi-k3".into());
        bound.scope = Some("another-provider".into());
        assert!(
            bound.provider_for(Path::new(""), &profile).is_none(),
            "a pick saved on a different provider never resolves against this one",
        );
        let free = Selection::legacy("kimi-k3".into());
        assert!(
            free.provider_for(Path::new(""), &profile).is_some(),
            "a pick saved without a provider scope runs on the profile",
        );
    }

    #[test]
    fn the_scope_key_separates_profiles_and_is_stable() {
        let one = Config { base_url: "http://127.0.0.1:9/v1".into(), api_key: "sk-a".into(), model: "a".into(), ..Config::default() };
        let mut other = one.clone();
        other.api_key = "sk-b".into();
        let key = provider_scope(&one).unwrap();
        assert!(!key.is_empty());
        assert_eq!(provider_scope(&one).unwrap(), key, "the same provider keeps one scope");
        assert_ne!(provider_scope(&other).unwrap(), key, "another credential is another scope");
    }

    #[test]
    fn a_route_with_neither_a_pin_nor_a_pick_has_nothing_to_report() {
        assert!(choice(None, None, None).is_none());
        assert!(choice(None, None, Some(Config::default())).is_none());
    }

    fn route(chat: &str) -> store::Route {
        store::Route {
            id: store::key("test-route", &chat).unwrap(),
            connection: "alpha".into(),
            room: Room { kind: RoomKind::Direct, chat: chat.into(), thread: None },
            session: None,
            blocked: false,
            revision: 0,
        }
    }

    fn profile() -> Config {
        Config { base_url: "http://127.0.0.1:9/v1".into(), model: "profile-model".into(), ..Config::default() }
    }

    fn seeded(policy: AccessPolicy, choice: Option<Selection>) -> (TempDir, Store) {
        let root = TempDir::new().unwrap();
        let store = Store::open(root.path()).unwrap();
        let route = route("dm");
        store.register_connection("alpha", "telegram", &policy).unwrap();
        store
            .write(|tx| {
                super::super::routes::insert_route(tx, &route)?;
                if let Some(choice) = choice {
                    tx.execute(
                        "INSERT INTO messaging_route_models(route,model) VALUES (?1,?2)",
                        params![route.id, choice.model],
                    )?;
                    tx.execute(
                        "INSERT INTO messaging_route_model_choices(route,choice) VALUES (?1,?2)",
                        params![route.id, serde_json::to_string(&choice)?],
                    )?;
                }
                Ok(())
            })
            .unwrap();
        (root, store)
    }

    #[test]
    fn a_chats_own_pick_is_what_its_next_turn_runs() {
        let (root, store) = seeded(AccessPolicy::default(), Some(Selection::legacy("kimi-k3".into())));
        let profile = profile();
        let view = view(&store, root.path(), &profile, &route("dm").id).expect("the route reports its pick");
        assert_eq!(view["model"], "kimi-k3");
        assert_eq!(view["source"], "selected");
        assert_eq!(view["available"], true);
        assert_eq!(view["provider"], crate::provider_label(&profile), "a pick with no endpoint runs on the profile");
        assert_eq!(view["provider_kind"], serde_json::to_value(profile.kind).unwrap());
    }

    #[test]
    fn a_pinned_room_model_is_reported_over_the_chats_pick() {
        let mut policy = AccessPolicy::default();
        policy.scope.rooms.insert(
            "dm".into(),
            RoomRules { turn: TurnPolicy { model: Some("pinned-model".into()), ..TurnPolicy::default() }, ..RoomRules::default() },
        );
        let (root, store) = seeded(policy, Some(Selection::legacy("kimi-k3".into())));
        let profile = profile();
        let view = view(&store, root.path(), &profile, &route("dm").id).expect("the route reports its pin");
        assert_eq!(view["model"], "pinned-model");
        assert_eq!(view["source"], "pinned");
        assert_eq!(view["available"], true);
        assert_eq!(view["provider"], crate::provider_label(&profile));
        assert!(view.get("group").is_none(), "a pinned model names no provider group");
    }

    #[test]
    fn a_pick_whose_endpoint_no_longer_loads_says_so() {
        let mut choice = Selection::legacy("kimi-k3".into());
        choice.endpoint = Some("retired".into());
        let (root, store) = seeded(AccessPolicy::default(), Some(choice));
        let profile = profile();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO messaging_route_model_scopes(route,provider) VALUES (?1,?2)",
                    params![route("dm").id, provider_scope(&profile).unwrap()],
                )?;
                Ok(())
            })
            .unwrap();
        let view = view(&store, root.path(), &profile, &route("dm").id).expect("the saved pick still names a model");
        assert_eq!(view["model"], "kimi-k3");
        assert_eq!(view["source"], "selected");
        assert_eq!(view["available"], false, "a retired endpoint is reported, never replaced by the profile default");
        assert_eq!(view["reason"], ENDPOINT_CHANGED);
        assert!(view.get("provider").is_none(), "an unrelated provider is not named for a pick that cannot load");
    }

    #[test]
    fn a_route_that_overrides_nothing_reports_nothing() {
        let (root, store) = seeded(AccessPolicy::default(), None);
        assert!(view(&store, root.path(), &profile(), &route("dm").id).is_none());
        assert!(view(&store, root.path(), &profile(), "missing-route").is_none(), "an unknown route is not a model");
    }
}
