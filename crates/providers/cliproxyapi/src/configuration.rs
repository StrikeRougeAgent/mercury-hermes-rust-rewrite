//! Read the upstream plugin's profile settings and keep its key references local.
use hermes_engine::{
    CLIPROXYAPI, Config, ProviderKind,
    cliproxyapi::{
        BillingGateway, CatalogMetadataPreference, CliproxyApiOptions, GroupOverride,
        ImportedProfile, ImportedSelection, Wire, root, valid_group,
    },
    fallback::{FallbackProvider, ImportedFallbacks},
    models::ConfiguredEndpoint,
};
use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use serde_yaml::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::Path,
    sync::Arc,
};

const LOCAL_KEY: &str = "CPA_LOCAL_API_KEY";
const LOCAL_URL: &str = "CPA_LOCAL_BASE_URL";
const FILE_BYTES: u64 = 1024 * 1024;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Instance {
    base_url: String,
    key_env: String,
    display_name: String,
    route_via: Option<String>,
    groups: Option<BTreeMap<String, Value>>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Group {
    models: Option<Vec<String>>,
    display_name: String,
    api_mode: Option<String>,
}

#[derive(Default)]
struct Profile {
    yaml: Value,
    endpoints: Vec<ConfiguredEndpoint>,
    issues: Vec<(Option<String>, String)>,
    fallbacks: ImportedFallbacks,
}

fn read(home: &Path, name: &str) -> Option<String> {
    let path = home.join(name);
    let metadata = fs::symlink_metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > FILE_BYTES {
        return None;
    }
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(FILE_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= FILE_BYTES).then_some(text)
}

fn yaml_profile(home: &Path) -> (Value, bool) {
    match read(home, "config.yaml") {
        Some(raw) => match serde_yaml::from_str::<Value>(&raw) {
            Ok(value) if value.is_mapping() || value.is_null() => (value, false),
            _ => (Value::Null, true),
        },
        None => (Value::Null, false),
    }
}

fn variable(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn environment(home: &Path) -> BTreeMap<String, String> {
    hermes_engine::shell::dotenv_values(home)
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn wire(value: Option<&str>) -> Result<Option<Wire>, ()> {
    match value.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(value) => Wire::ALL
            .iter()
            .copied()
            .find(|wire| wire.as_str() == value)
            .map(Some)
            .ok_or(()),
    }
}

fn option_text(value: &Value) -> Result<Option<&str>, ()> {
    if value.is_null() || value.is_string() {
        Ok(text(value))
    } else {
        Err(())
    }
}

fn resolved_key(env: &BTreeMap<String, String>, name: &str) -> String {
    if !variable(name) {
        return String::new();
    }
    env.get(name)
        .cloned()
        .or_else(|| std::env::var(name).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| HeaderValue::from_str(value).is_ok())
        .unwrap_or_default()
}

fn env_pointer(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(value) if value.trim().is_empty() => None,
        Value::String(value) if variable(value) => Some(value.clone()),
        _ => Some(String::new()),
    }
}

fn key_issue(name: &str, field: &str) -> String {
    if name.is_empty() {
        format!("Set {field} to an environment variable name")
    } else {
        format!("Set {name} to a valid key for {field}")
    }
}

fn route_name(name: &str) -> bool {
    name.strip_prefix("cpa-").is_some_and(|name| {
        !name.is_empty()
            && name.len() <= 129
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn imported_selection(
    raw: &Value,
    group: Option<String>,
) -> Result<ImportedSelection, &'static str> {
    let model = if raw.is_string() {
        raw
    } else {
        &raw["default"]
    };
    let model = option_text(model).map_err(|_| "model.default must name a model")?;
    let api_mode = option_text(&raw["api_mode"]).map_err(|_| "Invalid model.api_mode")?;
    let wire = wire(api_mode).map_err(|_| "Invalid model.api_mode")?;
    let base_url = option_text(&raw["base_url"])
        .map_err(|_| "Invalid model.base_url")?
        .map(|raw| {
            root(raw).map_err(|_| "Invalid model.base_url")?;
            Url::parse(raw)
                .map(|url| url.to_string())
                .map_err(|_| "Invalid model.base_url")
        })
        .transpose()?;
    Ok(ImportedSelection {
        model: model.map(str::to_owned),
        group,
        wire,
        base_url,
    })
}

fn match_selection(
    name: &str,
    inputs: &[(String, Value)],
) -> Result<(String, Option<String>), &'static str> {
    let candidates = inputs
        .iter()
        .filter_map(|(id, raw)| {
            let prefix = format!("cpa-{id}");
            if name == prefix {
                return Some((id, None, true));
            }
            let group = name.strip_prefix(&prefix)?.strip_prefix('-')?;
            valid_group(group).then(|| (id, Some(group), raw["groups"].get(group).is_some()))
        })
        .collect::<Vec<_>>();
    let mut exact = candidates.iter().filter(|(_, _, known)| *known);
    let chosen = exact.next();
    if chosen.is_some() && exact.next().is_some() {
        return Err(
            "The selected CLIProxyAPI provider name is ambiguous. Choose its endpoint and group separately",
        );
    }
    let (id, group, _) = chosen
        .or_else(|| candidates.iter().max_by_key(|(id, _, _)| id.len()))
        .ok_or("The selected CLIProxyAPI provider is not configured")?;
    Ok(((*id).clone(), group.map(str::to_owned)))
}

fn reasoning(profile: &Value) -> Option<String> {
    match text(&profile["agent"]["reasoning_effort"])? {
        "off" | "none" => Some("none".into()),
        value @ ("minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra") => {
            Some(value.into())
        }
        _ => None,
    }
}

fn metadata(profile: &Value, endpoint: &str) -> BTreeMap<String, CatalogMetadataPreference> {
    let mut entries = BTreeMap::<String, CatalogMetadataPreference>::new();
    let group_for = |name: &str| {
        if name == endpoint {
            Some(String::new())
        } else {
            name.strip_prefix(endpoint)?
                .strip_prefix('-')
                .filter(|name| valid_group(name))
                .map(str::to_owned)
        }
    };
    let overrides = |raw: &Value| {
        raw.as_mapping()
            .into_iter()
            .flatten()
            .take(2_000)
            .filter_map(|(id, value)| {
                let id = id
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() <= 1024)?;
                let value = serde_json::to_value(value)
                    .ok()
                    .filter(serde_json::Value::is_object)?;
                Some((id.to_owned(), value))
            })
            .collect::<BTreeMap<_, _>>()
    };
    for (name, raw) in profile["model_overrides"]
        .as_mapping()
        .into_iter()
        .flatten()
    {
        if let Some(group) = name.as_str().and_then(group_for) {
            entries
                .entry(group)
                .or_default()
                .model_overrides
                .extend(overrides(raw));
        }
    }
    for (name, raw) in profile["providers"].as_mapping().into_iter().flatten() {
        if let Some(group) = name.as_str().and_then(group_for) {
            let catalog_provider = text(&raw["catalog_provider"])
                .filter(|provider| {
                    provider.len() <= 64
                        && provider.bytes().all(|byte| {
                            byte.is_ascii_lowercase()
                                || byte.is_ascii_digit()
                                || matches!(byte, b'-' | b'_')
                        })
                })
                .map(str::to_owned);
            let defined = overrides(&raw["model_overrides"]);
            if catalog_provider.is_some() || !defined.is_empty() {
                let entry = entries.entry(group).or_default();
                entry.catalog_provider = catalog_provider;
                for (model, value) in defined {
                    let prior = entry
                        .model_overrides
                        .entry(model)
                        .or_insert_with(|| serde_json::json!({}));
                    if let (Some(fields), Some(overrides)) =
                        (prior.as_object_mut(), value.as_object())
                    {
                        fields.extend(overrides.clone());
                    }
                }
            }
        }
    }
    entries
}

fn import_instance(
    home: &Path,
    profile: &Value,
    id: &str,
    raw: &Value,
    selected: Option<ImportedSelection>,
    implicit_local: bool,
    env: &BTreeMap<String, String>,
    issues: &mut Vec<(Option<String>, String)>,
) -> Result<ConfiguredEndpoint, &'static str> {
    let input: Instance =
        serde_yaml::from_value(raw.clone()).map_err(|_| "Invalid CLIProxyAPI instance fields")?;
    let mut source = root(&input.base_url).map_err(|_| "Invalid CLIProxyAPI base_url")?;
    if !variable(&input.key_env) {
        return Err("Set key_env to a CLIProxyAPI client key variable name");
    }
    let mut issue = |text| issues.push((Some(id.to_owned()), text));
    let api_key = resolved_key(env, &input.key_env);
    if api_key.is_empty() && !implicit_local {
        issue(key_issue(&input.key_env, "key_env"));
    }
    let mut imported = ImportedProfile {
        source_key_env: input.key_env,
        source_base: Some(source.to_string()),
        management_key_env: env_pointer(&raw["mgmt_key_env"]),
        billing_key_env: env_pointer(&raw["route_key_env"]),
        selected,
        reasoning_effort: reasoning(profile),
        ..Default::default()
    };
    let mut options = CliproxyApiOptions::default();
    if let Some(name) = &imported.management_key_env {
        options.management_api_key = resolved_key(env, name);
        let reuses_source = *name == imported.source_key_env
            || !api_key.is_empty() && options.management_api_key == api_key;
        if reuses_source {
            options.management_api_key.clear();
        }
        if options.management_api_key.is_empty() {
            issue(key_issue(name, "mgmt_key_env"));
        }
        if !name.is_empty() && !reuses_source {
            let mut binding = ring::digest::Context::new(&ring::digest::SHA256);
            let scope = fs::canonicalize(home).unwrap_or_else(|_| home.to_owned());
            binding.update(scope.as_os_str().as_encoded_bytes());
            binding.update(&[0]);
            binding.update(name.as_bytes());
            options.management_binding = Some(
                binding
                    .finish()
                    .as_ref()
                    .try_into()
                    .expect("SHA-256 digest"),
            );
        }
    }

    let billing_key = |name: &str, management: &str| {
        let key = resolved_key(env, name);
        if name == imported.source_key_env
            || imported.management_key_env.as_deref() == Some(name)
            || key == api_key
            || key == management
        {
            String::new()
        } else {
            key
        }
    };

    if let Some(billing) = input
        .route_via
        .as_deref()
        .filter(|url| !url.trim().is_empty())
    {
        let base_url = root(billing)
            .map_err(|_| "Invalid CLIProxyAPI route_via")?
            .to_string();
        let name = imported.billing_key_env.get_or_insert_with(String::new);
        let key = billing_key(name, &options.management_api_key);
        if key.is_empty() {
            issue(key_issue(name, "route_key_env"));
        }
        options.billing = Some(BillingGateway {
            base_url,
            api_key: key,
        });
    } else {
        if imported.billing_key_env.is_some() {
            return Err("Set route_via before setting route_key_env");
        }
        if let Some(url) = imported
            .selected
            .as_ref()
            .and_then(|selected| selected.base_url.as_deref())
        {
            source = root(url).map_err(|_| "Invalid model.base_url")?;
        }
    }

    for (group, raw) in input.groups.unwrap_or_default() {
        if !valid_group(&group) {
            issue("Invalid CLIProxyAPI group name".into());
            continue;
        }
        let mut key = String::new();
        if let Some(name) = env_pointer(&raw["route_key_env"]) {
            if options.billing.is_some() {
                key = billing_key(&name, &options.management_api_key);
                if key.is_empty() {
                    issue(format!("{group}: {}", key_issue(&name, "route_key_env")));
                }
                imported.group_key_envs.insert(group.clone(), name);
            } else {
                let error = format!("{group}: Set route_via before setting a group route_key_env");
                issue(error.clone());
                imported.group_errors.insert(group.clone(), error);
            }
        }
        let entry = serde_yaml::from_value::<Group>(raw)
            .map_err(|_| "Invalid CLIProxyAPI group fields")
            .and_then(|entry| {
                let api_mode =
                    wire(entry.api_mode.as_deref()).map_err(|_| "Invalid group api_mode")?;
                let entry = GroupOverride {
                    models: entry.models.unwrap_or_default(),
                    display_name: entry.display_name,
                    api_mode,
                    billing_api_key: key,
                };
                entry
                    .validate()
                    .map_err(|_| "Invalid group display name or model pattern")?;
                Ok(entry)
            });
        match entry {
            Ok(entry) => {
                options.groups.insert(group, entry);
            }
            Err(error) => {
                let error = format!("{group}: {error}");
                issue(error.clone());
                imported.group_errors.insert(group, error);
            }
        }
    }

    let endpoint = format!("cpa-{id}");
    let model = imported
        .selected
        .as_ref()
        .and_then(|selection| selection.model.clone())
        .unwrap_or_default();
    let default_group = imported
        .selected
        .as_ref()
        .and_then(|selection| selection.group.clone());
    let preferred = imported.selected.is_some() && (!implicit_local || !api_key.is_empty());
    options.metadata = metadata(profile, &endpoint);
    options.imported = Some(imported);
    options
        .validate(&api_key)
        .map_err(|_| "Invalid or oversized CLIProxyAPI settings")?;
    let name = input.display_name.trim();
    let name = if name.is_empty() || name.chars().any(char::is_control) {
        format!("CLIProxyAPI {id}")
    } else {
        name.chars().take(128).collect::<String>()
    };
    Ok(ConfiguredEndpoint {
        id: endpoint,
        name,
        preferred,
        default_group,
        config: Config {
            kind: ProviderKind::CliProxyApi,
            base_url: source.to_string(),
            model,
            api_key,
            commandcode_env_zdr: None,
            cliproxyapi: Some(Arc::new(options)),
        },
    })
}

fn unavailable(id: &str, error: &str) -> ConfiguredEndpoint {
    let mut options = CliproxyApiOptions::default();
    options.imported = Some(ImportedProfile {
        error: Some(error.to_owned()),
        ..Default::default()
    });
    ConfiguredEndpoint {
        id: id.to_owned(),
        name: format!("CLIProxyAPI {}", id.trim_start_matches("cpa-")),
        config: Config {
            kind: ProviderKind::CliProxyApi,
            base_url: CLIPROXYAPI.into(),
            cliproxyapi: Some(Arc::new(options)),
            ..Default::default()
        },
        preferred: true,
        default_group: None,
    }
}

fn load(home: &Path) -> Profile {
    let (yaml, failed) = yaml_profile(home);
    let mut profile = Profile {
        yaml,
        ..Default::default()
    };
    if failed {
        profile.issues.push((
            None,
            "Could not read CLIProxyAPI configuration from config.yaml".into(),
        ));
        return profile;
    }
    let raw = &profile.yaml["cliproxyapi"]["instances"];
    if !raw.is_null() && !raw.is_mapping() {
        profile
            .issues
            .push((None, "cliproxyapi.instances must be a map of pools".into()));
    }
    let env = environment(home);
    let mut inputs: Vec<_> = raw
        .as_mapping()
        .into_iter()
        .flatten()
        .take(64)
        .filter_map(|(name, raw)| {
            let name = name.as_str().filter(|name| valid_group(name));
            if name.is_none() {
                profile
                    .issues
                    .push((None, "Invalid CLIProxyAPI instance name".into()));
            }
            name.map(|name| (name.to_owned(), raw.clone()))
        })
        .collect();
    let implicit = raw.is_null() || raw.as_mapping().is_some_and(|pools| pools.is_empty());
    if implicit {
        let local = env
            .get(LOCAL_URL)
            .cloned()
            .or_else(|| std::env::var(LOCAL_URL).ok())
            .unwrap_or_default();
        let base = if local.trim().is_empty() {
            CLIPROXYAPI
        } else {
            local.trim()
        };
        let raw = serde_yaml::to_value(serde_json::json!({"base_url":base,"key_env":LOCAL_KEY}))
            .expect("local CLIProxyAPI config");
        inputs.push(("local".into(), raw));
    }
    inputs.sort_by(|(a, _), (b, _)| a.cmp(b));

    apply_fallback_diagnostics(&mut profile, &inputs);
    let model = &profile.yaml["model"];
    let provider = text(&model["provider"]);
    let explicit = provider.is_some_and(|name| name.starts_with("cpa-"));
    let target = match provider {
        Some(name) if explicit => match_selection(name, &inputs).map(Some),
        None if implicit => Ok(Some(("local".into(), None))),
        _ => Ok(None),
    };
    let selected = target.and_then(|target| {
        target
            .map(|(id, group)| imported_selection(model, group).map(|selection| (id, selection)))
            .transpose()
    });
    if let Err(error) = selected {
        profile.issues.push((None, error.into()));
        if explicit {
            let id = provider
                .filter(|name| route_name(name))
                .unwrap_or("cpa-unavailable");
            // The broken explicit default must take precedence over the ordinary host default.
            // Keep healthy pools available and emit one placeholder for the invalid route.
            profile.endpoints.push(unavailable(id, error));
        }
    }
    for (id, raw) in inputs {
        let endpoint = format!("cpa-{id}");
        if profile.endpoints.iter().any(|entry| entry.id == endpoint) {
            continue;
        }
        let wants = selected
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .filter(|(pool, _)| pool == &id)
            .map(|(_, value)| value.clone());
        let is_default = wants.is_some() && explicit;
        match import_instance(
            home,
            &profile.yaml,
            &id,
            &raw,
            wants,
            implicit && !explicit,
            &env,
            &mut profile.issues,
        ) {
            Ok(entry) => profile.endpoints.push(entry),
            Err(error) => {
                profile.issues.push((Some(id), error.into()));
                if is_default {
                    profile.endpoints.push(unavailable(&endpoint, error));
                }
            }
        }
    }
    profile
}

pub(super) fn endpoints(home: &Path) -> Vec<ConfiguredEndpoint> {
    load(home).endpoints
}

fn fallback_list(
    branch: &Value,
    inputs: &[(String, Value)],
    issues: &mut Vec<(Option<String>, String)>,
) -> Option<Vec<FallbackProvider>> {
    if branch.is_null() {
        return None;
    }
    let Some(entries) = branch.as_sequence() else {
        issues.push((None, "fallback_providers must be a list".into()));
        return None;
    };
    let mut routes = Vec::new();
    for entry in entries {
        let Some(name) = text(&entry["provider"]).filter(|name| name.starts_with("cpa-")) else {
            continue;
        };
        let route = (|| -> Result<FallbackProvider, &'static str> {
            let (id, group) = match_selection(name, inputs)?;
            let selection = imported_selection(entry, group)?;
            let model = text(&entry["model"])
                .filter(|model| model.len() <= 256 && !model.chars().any(char::is_control))
                .ok_or("Select a model for the CLIProxyAPI fallback")?;
            Ok(FallbackProvider {
                provider: format!("endpoint:cpa-{id}"),
                provider_group: selection.group,
                model: model.into(),
                api_mode: selection.wire,
                base_url: selection.base_url,
            })
        })();
        match route {
            Ok(route) if !routes.contains(&route) && routes.len() < 8 => routes.push(route),
            Ok(_) => (),
            Err(error) => issues.push((None, error.into())),
        }
    }
    (!routes.is_empty() || entries.is_empty()).then_some(routes)
}

fn apply_fallback_diagnostics(profile: &mut Profile, inputs: &[(String, Value)]) {
    profile.fallbacks = ImportedFallbacks {
        primary: fallback_list(
            &profile.yaml["fallback_providers"],
            inputs,
            &mut profile.issues,
        ),
        delegation: fallback_list(
            &profile.yaml["delegation"]["fallback_providers"],
            inputs,
            &mut profile.issues,
        ),
    };
}

pub(super) fn fallbacks(home: &Path) -> ImportedFallbacks {
    let (yaml, _) = yaml_profile(home);
    if yaml["fallback_providers"].is_null() && yaml["delegation"]["fallback_providers"].is_null() {
        return ImportedFallbacks::default();
    }
    load(home).fallbacks
}

pub(super) fn diagnostics(home: &Path, pool: Option<&str>) -> Vec<String> {
    let selected = pool.map(|name| name.strip_prefix("cpa-").unwrap_or(name));
    load(home)
        .issues
        .into_iter()
        .filter(|(name, _)| selected.is_none_or(|selected| name.as_deref() == Some(selected)))
        .map(|(name, detail)| match name {
            Some(name) => format!("CLIProxyAPI {name}: {detail}"),
            None => detail,
        })
        .take(32)
        .collect()
}

pub(super) fn status_enabled(home: &Path) -> bool {
    let (yaml, _) = yaml_profile(home);
    yaml["cliproxyapi"]["status_enabled"]
        .as_bool()
        .unwrap_or(true)
}

pub(super) fn credential_variables(home: &Path) -> Vec<String> {
    let (yaml, _) = yaml_profile(home);
    let raw = &yaml["cliproxyapi"]["instances"];
    let Some(instances) = raw.as_mapping().filter(|pools| !pools.is_empty()) else {
        return vec![LOCAL_KEY.into()];
    };
    let mut variables = BTreeSet::new();
    for (_, raw) in instances.iter().take(64) {
        variables.extend(
            ["key_env", "mgmt_key_env", "route_key_env"]
                .iter()
                .filter_map(|key| env_pointer(&raw[*key]))
                .filter(|name| !name.is_empty()),
        );
        variables.extend(
            raw["groups"]
                .as_mapping()
                .into_iter()
                .flatten()
                .take(32)
                .filter_map(|(_, group)| env_pointer(&group["route_key_env"]))
                .filter(|name| !name.is_empty()),
        );
    }
    variables.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_named_routes_and_resolves_the_longest_instance_name() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.yaml"),
            r#"
cliproxyapi:
  instances:
    home:
      base_url: http://127.0.0.1:8317
      key_env: TEST_PROXY_CLIENT
    home-backup:
      base_url: http://127.0.0.1:9317/v1
      key_env: TEST_PROXY_CLIENT
      mgmt_key_env: TEST_PROXY_MGMT
      display_name: Backup CPA
      route_via: https://billing.example.test
      route_key_env: TEST_PROXY_BILLING
      groups:
        claude:
          api_mode: chat_completions
          route_key_env: TEST_PROXY_GROUP
model:
  provider: cpa-home-backup-claude
  default: claude-fixture
"#,
        )
        .unwrap();
        fs::write(
            home.path().join(".env"),
            concat!(
                "TEST_PROXY_CLIENT='client-fixture'\n",
                "export TEST_PROXY_MGMT=management-fixture # separate key\n",
                "TEST_PROXY_BILLING=billing-fixture\n",
                "TEST_PROXY_GROUP=group-fixture\n",
            ),
        )
        .unwrap();
        let rows = endpoints(home.path());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, "cpa-home");
        assert!(!rows[0].preferred);
        let chosen = &rows[1];
        assert_eq!(chosen.id, "cpa-home-backup");
        assert_eq!(chosen.name, "Backup CPA");
        assert!(chosen.preferred);
        assert_eq!(chosen.default_group.as_deref(), Some("claude"));
        assert_eq!(chosen.config.model, "claude-fixture");
        assert_eq!(chosen.config.api_key, "client-fixture");
        let options = chosen.config.cliproxyapi.as_ref().unwrap();
        assert_eq!(options.management_api_key, "management-fixture");
        assert_eq!(options.billing_key(Some("claude")), Some("group-fixture"));
        assert_eq!(
            options.groups["claude"].api_mode,
            Some(Wire::ChatCompletions)
        );
        assert!(credential_variables(home.path()).contains(&"TEST_PROXY_GROUP".into()));
    }

    #[test]
    fn imports_a_zero_config_loopback_endpoint() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(".env"),
            "CPA_LOCAL_API_KEY=local-fixture\nCPA_LOCAL_BASE_URL=http://127.0.0.1:9317\n",
        )
        .unwrap();
        let rows = endpoints(home.path());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "cpa-local");
        assert!(rows[0].preferred);
        assert_eq!(rows[0].config.base_url, "http://127.0.0.1:9317/");
        assert_eq!(rows[0].config.api_key, "local-fixture");

        // Profile loads resolve keys afresh, including when two gateways use the same variable.
        let other = tempfile::tempdir().unwrap();
        fs::write(other.path().join(".env"), "CPA_LOCAL_API_KEY=other-fixture\n").unwrap();
        fs::write(home.path().join(".env"), "CPA_LOCAL_API_KEY=rotated-fixture\n").unwrap();
        assert_eq!(endpoints(home.path())[0].config.api_key, "rotated-fixture");
        assert_eq!(endpoints(other.path())[0].config.api_key, "other-fixture");
    }

    #[test]
    fn billing_bindings_distinguish_unset_defaults_and_group_keys() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.yaml"),
            r#"
cliproxyapi:
  instances:
    work:
      base_url: http://127.0.0.1:9317/v1
      key_env: TEST_CPA_CLIENT
      mgmt_key_env: TEST_CPA_MGMT
      route_via: https://billing.example.test
      route_key_env: TEST_CPA_DEFAULT
      groups:
        devin: {route_key_env: TEST_CPA_DEVIN, api_mode: ""}
        codex: {route_key_env: TEST_CPA_CODEX}
        claude: {models: null}
model: {provider: cpa-work-devin, default: devin/model}
"#,
        )
        .unwrap();
        let dotenv = home.path().join(".env");
        let keys = "TEST_CPA_CLIENT=client-fixture\nTEST_CPA_MGMT=admin-fixture\nTEST_CPA_DEVIN=devin-fixture\nTEST_CPA_CODEX=\n";
        fs::write(&dotenv, format!("{keys}TEST_CPA_DEFAULT=\n")).unwrap();
        let mut rows = endpoints(home.path());
        let entry = rows.remove(0);
        assert!(entry.preferred);
        assert!(entry.config.validate_model_route(Some("devin")).is_ok());
        assert!(
            entry
                .config
                .validate_model_route(None)
                .unwrap_err()
                .to_string()
                .contains("TEST_CPA_DEFAULT")
        );
        assert_eq!(
            entry
                .config
                .cliproxyapi
                .as_ref()
                .unwrap()
                .management_api_key,
            "admin-fixture"
        );
        assert_eq!(
            entry.config.cliproxyapi.as_ref().unwrap().groups["devin"].api_mode,
            None
        );

        fs::write(dotenv, format!("{keys}TEST_CPA_DEFAULT=default-fixture\n")).unwrap();
        let entry = endpoints(home.path()).remove(0);
        assert!(entry.config.validate_model_route(None).is_ok());
        assert!(entry.config.validate_model_route(Some("claude")).is_ok());
        assert!(
            entry
                .config
                .validate_model_route(Some("codex"))
                .unwrap_err()
                .to_string()
                .contains("TEST_CPA_CODEX")
        );
    }

    #[test]
    fn invalid_explicit_selection_stays_visible_and_unready() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.yaml"),
            r#"
cliproxyapi:
  instances:
    work: {base_url: http://127.0.0.1:9317, key_env: TEST_CPA_CLIENT}
    other: {base_url: http://127.0.0.1:9318, key_env: TEST_CPA_OTHER}
model: {provider: cpa-work, default: model, api_mode: broken}
"#,
        )
        .unwrap();
        fs::write(
            home.path().join(".env"),
            "TEST_CPA_CLIENT=work-fixture\nTEST_CPA_OTHER=other-fixture\n",
        )
        .unwrap();
        let rows = endpoints(home.path());
        assert_eq!(rows.len(), 2);
        let entry = rows.iter().find(|entry| entry.preferred).unwrap();
        assert_eq!(entry.id, "cpa-work");
        assert!(
            entry
                .config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("model.api_mode")
        );
        assert!(
            rows.iter()
                .any(|row| row.id == "cpa-other" && !row.preferred)
        );
    }

    #[test]
    fn local_missing_key_is_browsable_without_becoming_the_default() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(".env"),
            "CPA_LOCAL_API_KEY=\nCPA_LOCAL_BASE_URL=http://127.0.0.1:9317\n",
        )
        .unwrap();
        let mut entry = endpoints(home.path()).remove(0);
        entry.config.model = "local-model".into();
        assert_eq!(entry.id, "cpa-local");
        assert!(!entry.preferred);
        assert!(
            entry
                .config
                .validate_model_route(None)
                .unwrap_err()
                .to_string()
                .contains("CPA_LOCAL_API_KEY")
        );
    }

    #[test]
    fn imported_preferences_and_explicit_empty_delegation_are_profile_local() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.yaml"),
            r#"
cliproxyapi:
  status_enabled: false
  instances:
    work: {base_url: http://127.0.0.1:9317, key_env: TEST_CPA_CLIENT}
model:
  provider: cpa-work
  default: claude/model
  api_mode: chat_completions
  base_url: http://127.0.0.1:9318/override/v1
agent:
  reasoning_effort: low
model_overrides:
  cpa-work:
    claude/model: {context_window: 6000, supports_vision: true}
providers:
  cpa-work:
    catalog_provider: anthropic
    model_overrides:
      claude/model: {context_window: 8000}
fallback_providers:
  - {provider: cpa-work-claude, model: claude/fallback, api_mode: anthropic_messages}
delegation:
  fallback_providers: []
"#,
        )
        .unwrap();
        fs::write(home.path().join(".env"), "TEST_CPA_CLIENT=client-fixture\n").unwrap();
        let config = endpoints(home.path()).remove(0).config;
        assert_eq!(config.base_url, "http://127.0.0.1:9318/override");
        let options = config.cliproxyapi.unwrap();
        assert_eq!(
            options.metadata[""].catalog_provider.as_deref(),
            Some("anthropic")
        );
        let entry = &options.metadata[""].model_overrides["claude/model"];
        assert_eq!(entry["context_window"], 8000);
        assert_eq!(entry["supports_vision"], true);
        let selected = options.selected_route("claude/model", None).unwrap();
        assert_eq!(selected.wire, Some(Wire::ChatCompletions));
        assert_eq!(
            selected.base_url.as_deref(),
            Some("http://127.0.0.1:9318/override/v1")
        );
        assert_eq!(
            options
                .imported
                .as_ref()
                .unwrap()
                .reasoning_effort
                .as_deref(),
            Some("low")
        );
        let routes = fallbacks(home.path());
        assert!(routes.delegation.unwrap().is_empty());
        let fallback = routes.primary.unwrap().remove(0);
        assert_eq!(fallback.provider, "endpoint:cpa-work");
        assert_eq!(fallback.provider_group.as_deref(), Some("claude"));
        assert_eq!(fallback.api_mode, Some(Wire::AnthropicMessages));
        assert!(!status_enabled(home.path()));
    }

    #[test]
    fn selected_billing_destination_and_wire_are_part_of_the_route_identity() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(".env"),
            "TEST_CPA_SOURCE=source\nTEST_CPA_BILLING=billing\n",
        )
        .unwrap();
        let load = |url: &str, mode: &str| {
            fs::write(
                home.path().join("config.yaml"),
                format!(
                    r#"
cliproxyapi:
  instances:
    work:
      base_url: http://127.0.0.1:9317
      key_env: TEST_CPA_SOURCE
      route_via: https://gateway.example.test
      route_key_env: TEST_CPA_BILLING
model: {{provider: cpa-work, default: claude/model, base_url: {url}, api_mode: {mode}}}
"#
                ),
            )
            .unwrap();
            endpoints(home.path()).remove(0).config
        };
        let original = load("https://gateway.example.test/v1", "chat_completions");
        let moved = load("https://other.example.test/v1", "chat_completions");
        let rewired = load("https://gateway.example.test/v1", "anthropic_messages");
        assert_eq!(original.base_url, moved.base_url);
        assert_ne!(crate::identity(&original), crate::identity(&moved));
        assert_ne!(crate::identity(&original), crate::identity(&rewired));
    }
}
