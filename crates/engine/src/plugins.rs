//! Catalog plugins the Rust runtime can run: Agent Plugins v1 packages
//! (plugin.json + mcp.json + skills/), the format hermes_cli/agent_plugins.py
//! loads. `install` clones the catalog's repository at its exact pinned SHA
//! (README rule 2) and copies the entry's subdir to <root>/plugins/<name>;
//! its skills join the skill store and its MCP servers (streamable-http or
//! stdio) are connected for every turn while the plugin is enabled. Python
//! (`plugin.yaml` + `__init__.py`) plugins run in hermes-python-host, which
//! embeds the CPython runtime shipped with the app and implements PluginHost;
//! their `python_dependencies` are installed (wheels only) into a per-install
//! package generation in the plugin's data folder. Plugins that import Hermes
//! internals fall back to the installed Hermes Python agent. The bridge loads them with
//! Hermes's own PluginManager.
use crate::mcp::{Mcp, Stdio};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, path::{Component, Path, PathBuf}, process::Command};

mod provenance;
mod python_packages;
mod runtime;
pub mod contract;
pub mod updates;
#[cfg(test)]
mod provenance_tests;
pub use provenance::{
    DependencyApproval, PluginPolicy, PluginProvenance, PluginSource, ProvenanceState,
    ProvenanceStatus, Revocation, provenance_status, write_policy,
};
pub(crate) use provenance::PluginAdmission;
use provenance::require_admitted;
pub use runtime::{ContributionKind, PluginCommand, PluginContribution, PluginRuntime, PluginStatus, PythonMemory, PythonPlugin};
pub(crate) mod contributions;

const PLUGIN_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

/// One catalog entry, as the plugin-catalog YAML pins it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CatalogEntry { pub name: String, pub title: String, pub repo: String, pub sha: String, pub subdir: String }

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Installed {
    pub name: String, pub title: String, pub version: String, pub description: String, pub sha: String,
    pub enabled: bool, pub servers: Vec<String>, pub skills: Vec<String>,
    #[serde(default)]
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python_package_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<PluginProvenance>,
}

fn dir(root: &Path) -> PathBuf { root.join("plugins") }
fn index(root: &Path) -> PathBuf { dir(root).join("installed.json") }
pub fn installed(root: &Path) -> Result<Vec<Installed>> {
    match fs::read(index(root)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("Invalid plugins/installed.json")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
pub(crate) fn stamp_fixture(root: &Path, mut plugin: Installed) -> Installed {
    let checkout = dir(root).join(&plugin.name);
    let package = read_package(&checkout).unwrap();
    let packages = if package.servers.contains_key("python") {
        let data = root.join("plugin-data").join(&plugin.name);
        fs::create_dir_all(&data).unwrap();
        if plugin.python_package_generation.is_none() {
            let directory = python_packages::stage(&data).unwrap();
            plugin.python_package_generation = Some(python_packages::selector(&directory).unwrap());
            let _ = directory.keep();
        }
        Some(python_packages::selected(&data, plugin.python_package_generation.as_deref()).unwrap())
    } else {
        None
    };
    plugin.sha = "f".repeat(40);
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/plugins".into(),
        sha: plugin.sha.clone(),
        ..Default::default()
    }).unwrap();
    plugin.provenance = Some(PluginProvenance::capture(
        source, &checkout, &package.python_dependencies, packages.as_deref(),
    ).unwrap());
    plugin
}
fn open_install_lock(root: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(dir(root).join(".install.lock"))?)
}

struct InstallationLock(fs::File);

/// A held profile install or deletion fence. Like `InstallationLock` it unlocks before closing:
/// a program being started at that moment shares the open file until it runs, so closing alone
/// can leave the fence held long enough to refuse the next installer or deletion.
pub struct FenceLock(fs::File);

impl Drop for FenceLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Drop for InstallationLock {
    fn drop(&mut self) {
        // A concurrently spawned child can retain the open file description
        // until exec. Release the lock before closing our own reference.
        let _ = self.0.unlock();
    }
}

fn profile_parent(home: &Path) -> Option<&Path> {
    home.parent().filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
}

fn open_profile_install_fence(home: &Path, parent: &Path) -> Result<fs::File> {
    let mut name = std::ffi::OsString::from(".plugin-install-");
    name.push(home.file_name().context("The plugin profile has no name")?);
    name.push(".lock");
    Ok(fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(parent.join(name))?)
}

/// Fence profile deletion against dependency staging and plugin publication.
/// Keep the guard until deletion finishes. The file is outside the profile.
pub fn lock_profile_plugin_deletion(home: &Path) -> Result<Option<FenceLock>> {
    let home = match home.canonicalize() {
        Ok(home) => home,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(parent) = profile_parent(home) else {
                return Ok(None);
            };
            let parent = match parent.canonicalize() {
                Ok(parent) => parent,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            parent.join(home.file_name().context("The plugin profile has no name")?)
        }
        Err(error) => return Err(error.into()),
    };
    let Some(parent) = profile_parent(&home) else {
        return Ok(None);
    };
    let lock = open_profile_install_fence(&home, parent)?;
    crate::file_lock::exclusive(&lock).context("A plugin installation is in progress for this profile")?;
    Ok(Some(FenceLock(lock)))
}

fn lock_profile_plugin_install(home: &Path) -> Result<Vec<FenceLock>> {
    let mut scopes = Vec::new();
    let mut current = home;
    while let Some(parent) = profile_parent(current) {
        scopes.push((current, parent));
        // A bot can be inside another profile. Its install also fences deletion
        // of any enclosing profile.
        current = parent.parent().context("The profile store has no parent")?;
    }
    let locks = scopes.into_iter().rev().map(|(home, parent)| {
        let lock = open_profile_install_fence(home, parent)?;
        crate::file_lock::shared(&lock).context("The profile is being deleted")?;
        Ok(FenceLock(lock))
    }).collect::<Result<Vec<_>>>()?;
    ensure!(home.is_dir(), "The plugin profile no longer exists");
    Ok(locks)
}

fn lock_installation(root: &Path) -> Result<InstallationLock> {
    let lock = open_install_lock(root)?;
    lock.try_lock().context("Another plugin operation is using the installed packages")?;
    Ok(InstallationLock(lock))
}

fn wait_for_installation(root: &Path) -> Result<InstallationLock> {
    use std::time::{Duration, Instant};

    let lock = open_install_lock(root)?;
    let started = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(InstallationLock(lock)),
            Err(fs::TryLockError::WouldBlock) if started.elapsed() < Duration::from_secs(45) => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error).context("Could not lock the installed plugin packages for publication"),
        }
    }
}

fn lock_plugin_startup(root: &Path) -> Result<InstallationLock> {
    let lock = open_install_lock(root)?;
    crate::file_lock::shared(&lock).context("The plugin is being installed or changed")?;
    Ok(InstallationLock(lock))
}

fn save(root: &Path, list: &[Installed]) -> Result<()> {
    fs::create_dir_all(dir(root))?;
    let temp = tempfile::NamedTempFile::new_in(dir(root))?;
    serde_json::to_writer_pretty(temp.as_file(), list)?;
    temp.persist(index(root))?;
    Ok(())
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.contains("--") && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
}
fn inside(base: &Path, relative: &str) -> Option<PathBuf> {
    let path = Path::new(relative);
    (!relative.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))).then(|| base.join(path))
}

/// Clone `entry` at its pinned commit and install it. Blocking (git): run off the UI thread.
pub fn install(root: &Path, entry: &CatalogEntry) -> Result<Installed> {
    install_checked(root, entry, None)
}

fn install_checked(root: &Path, entry: &CatalogEntry, expected: Option<&PluginSource>) -> Result<Installed> {
    ensure!(valid_name(&entry.name), "That plugin name is not valid");
    let pin = PluginSource::from_catalog(entry)?;
    let home = root.canonicalize().context("The plugin profile no longer exists")?;
    let root = home.as_path();
    let _profiles = lock_profile_plugin_install(root)?;
    PluginPolicy::read(root)?.check_source(&entry.name, &pin)?;
    check_update_source(&installed(root)?, &entry.name, &pin, expected)?;
    fs::create_dir_all(dir(root))?;
    let staging = tempfile::tempdir_in(dir(root))?;
    checkout_pinned(staging.path(), &entry.repo, &pin.commit)?;
    let mut source = staging.path().to_path_buf();
    for part in pin.subdir.split('/').filter(|part| !part.is_empty()) {
        source.push(part);
        let meta = fs::symlink_metadata(&source).context("The pinned plugin subdirectory is unavailable")?;
        ensure!(meta.is_dir() && !meta.file_type().is_symlink(), "The pinned plugin subdirectory must be a directory");
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            ensure!(meta.file_attributes() & 0x400 == 0, "The pinned plugin subdirectory must not be a reparse point");
        }
    }
    install_checkout(root, entry, &source, expected, install_python_dependencies)
}

fn checkout_pinned(staging: &Path, repo: &str, sha: &str) -> Result<()> {
    let git = |args: &[&str]| -> Result<Vec<u8>> {
        let out = Command::new("git").args(["-c", "http.followRedirects=false"])
            .args(args).current_dir(staging).env("GIT_TERMINAL_PROMPT", "0").output().context("git is not available on this computer")?;
        ensure!(out.status.success(), "git {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
        Ok(out.stdout)
    };
    git(&["init", "-q"])?;
    let destination = git(&["ls-remote", "--get-url", "--", repo])?;
    ensure!(String::from_utf8_lossy(&destination).trim() == repo, "Git configuration rewrote the reviewed plugin repository URL");
    git(&["fetch", "-q", "--no-tags", "--depth", "1", repo, sha])?;
    git(&["checkout", "-q", "--detach", "FETCH_HEAD"])?;
    let head = git(&["rev-parse", "--verify", "HEAD^{commit}"])?;
    ensure!(String::from_utf8_lossy(&head).trim() == sha, "The fetched plugin did not match its exact commit pin");
    Ok(())
}

fn check_update_source(list: &[Installed], name: &str, pin: &PluginSource, expected: Option<&PluginSource>) -> Result<()> {
    let previous = list.iter().find(|p| p.name == name);
    if let Some(expected) = expected {
        ensure!(
            previous.is_some_and(|p| p.sha == expected.commit &&
                p.provenance.as_ref().is_some_and(|proof| proof.version == 1 && proof.source == *expected)),
            "The installed plugin changed while the automatic update was pending"
        );
    }
    if let Some(previous) = previous.and_then(|p| p.provenance.as_ref()) {
        ensure!(
            previous.source.same_location(pin),
            "The plugin source changed. Review the new source, then uninstall and reinstall to use it"
        );
    }
    Ok(())
}

fn install_python_dependencies(target: &Path, requirements: &[String]) -> Result<()> {
    let host = python_host().context("This plugin needs Python packages, and this build of Hermes has no Python runtime")?;
    let output = Command::new(host)
        .arg("install")
        .arg(target)
        .args(requirements)
        .output()
        .context("Could not start hermes-python-host")?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let details = stderr.lines().chain(stdout.lines())
            .filter(|line| line.contains("ERROR") || line.contains("rror:"))
            .collect::<Vec<_>>()
            .join(" ");
        bail!("Could not install the plugin's Python packages ({}): {}", requirements.join(", "), details.trim());
    }
    Ok(())
}

fn install_checkout(
    root: &Path,
    entry: &CatalogEntry,
    source: &Path,
    expected: Option<&PluginSource>,
    install_dependencies: impl FnOnce(&Path, &[String]) -> Result<()>,
) -> Result<Installed> {
    ensure!(valid_name(&entry.name), "That plugin name is not valid");
    let pin = PluginSource::from_catalog(entry)?;
    let policy = PluginPolicy::read(root)?;
    policy.check_source(&entry.name, &pin)?;
    check_update_source(&installed(root)?, &entry.name, &pin, expected)?;
    let checkout = stage_tree(source, &dir(root))?;
    let package = read_package(checkout.path())?;
    policy.check_candidate(&entry.name, &pin, &package.python_dependencies)?;
    let materialized = PluginProvenance::capture(pin.clone(), checkout.path(), &package.python_dependencies, None)?;
    let data = root.join("plugin-data").join(&entry.name);
    fs::create_dir_all(&data)?;
    let staged = if package.servers.contains_key("python") {
        ensure!(
            python_host().is_some() || python_hermes().is_some(),
            "This build has no Python runtime for Hermes plugins"
        );
        let staged = python_packages::stage(&data)?;
        if !package.python_dependencies.is_empty() {
            PluginPolicy::read(root)?.check_candidate(&entry.name, &pin, &package.python_dependencies)?;
            install_dependencies(staged.path(), &package.python_dependencies)?;
        }
        Some(staged)
    } else {
        None
    };
    let python_package_generation = staged.as_ref().map(python_packages::selector).transpose()?;
    let provenance = PluginProvenance::capture(
        pin, checkout.path(), &package.python_dependencies, staged.as_ref().map(|dir| dir.path()),
    )?;
    ensure!(provenance.checkout_sha256 == materialized.checkout_sha256, "The staged plugin checkout changed");
    // Catalog installs run off the UI thread, so wait for any Python startup
    // to finish loading the current checkout before publishing the replacement.
    let _lock = wait_for_installation(root)?;
    PluginPolicy::read(root)?.check_candidate(&entry.name, &provenance.source, &package.python_dependencies)?;
    let previous = installed(root)?;
    check_update_source(&previous, &entry.name, &provenance.source, expected)?;
    let old = previous.iter().find(|plugin| plugin.name == entry.name);
    let revision = old.map_or(0, |plugin| plugin.revision).saturating_add(1);
    let enabled = old.is_none_or(|plugin| plugin.enabled);
    let record = Installed {
        name: entry.name.clone(),
        title: if entry.title.is_empty() { package.name.clone() } else { entry.title.clone() },
        version: package.version,
        description: package.description,
        sha: provenance.source.commit.clone(),
        enabled,
        servers: package.servers.into_keys().collect(),
        skills: package.skills.iter().map(|(name, _)| name.clone()).collect(),
        revision,
        python_package_generation,
        provenance: Some(provenance),
    };
    // A running copy holds its files open on Windows. The gateway ends a disabled plugin.
    let was_enabled = old.is_some_and(|plugin| plugin.enabled);
    if was_enabled {
        let mut paused = previous.clone();
        for plugin in paused.iter_mut().filter(|plugin| plugin.name == entry.name) {
            plugin.enabled = false;
            plugin.revision = revision;
        }
        save(root, &paused)?;
    }
    let target = dir(root).join(&entry.name);
    let published = replace_tree(checkout.path(), &target).and_then(|mut replaced| {
        let result = (|| -> Result<()> {
            require_admitted(root, &record)?;
            let prefix = format!("plugin/{}/", entry.name);
            let docs = package.skills.into_iter().map(|(skill, doc)| (format!("{prefix}{skill}"), doc)).collect();
            let mut next = previous.clone();
            next.retain(|plugin| plugin.name != entry.name);
            next.push(record.clone());
            crate::skill_catalog::publish_plugin_documents(root, &prefix, docs, || {
                if old.is_some() {
                    crate::settings::ProfileSettings::invalidate_plugin_memory(root, &entry.name)?;
                }
                save(root, &next)
            })
        })();
        match result {
            Ok(()) => {
                replaced.keep();
                Ok(())
            }
            Err(error) => {
                replaced.restore().with_context(|| format!("Could not roll back the rejected plugin update: {error:#}"))?;
                Err(error)
            }
        }
    });
    if let Err(error) = published {
        if let Some(old) = old.filter(|plugin| plugin.enabled) {
            if let Err(recovery) = require_admitted(root, old) {
                return Err(error.context(format!("The previous plugin stays disabled: {recovery:#}")));
            }
            save(root, &previous).with_context(|| format!("Could not restore the previous plugin record after: {error:#}"))?;
        }
        return Err(error);
    }
    if let Some(staged) = staged {
        // Published generations may be mapped in another process. Only
        // unpublished generations are automatically removed by TempDir.
        let _ = staged.keep();
    }
    Ok(record)
}

pub fn set_enabled(root: &Path, name: &str, on: bool) -> Result<()> {
    let _lock = lock_installation(root)?;
    let mut list = installed(root)?;
    let plugin = list.iter_mut().find(|p| p.name == name).context("That plugin is not installed")?;
    if on {
        require_admitted(root, plugin)?;
    }
    let changed = plugin.enabled != on;
    if changed {
        plugin.revision = plugin.revision.saturating_add(1);
        plugin.enabled = on;
    }
    let ids: Vec<String> = plugin.skills.iter().map(|s| format!("plugin/{name}/{s}")).collect();
    let commit = || -> Result<()> {
        if changed {
            crate::settings::ProfileSettings::invalidate_plugin_memory(root, name)?;
            save(root, &list)?;
        }
        Ok(())
    };
    if on {
        crate::skill_catalog::commit_plugin_enable(root, &ids, commit)
    } else {
        commit()
    }
}

/// The streamable-http servers of an installed plugin, for sign-in: (server name, url).
pub fn http_servers(root: &Path, name: &str) -> Result<Vec<(String, String)>> {
    ensure!(valid_name(name), "That plugin name is not valid");
    let package = read_package(&dir(root).join(name))?;
    Ok(package.servers.into_iter().filter_map(|(n, s)| match s { Server::Http { url, .. } => Some((n, url)), _ => None }).collect())
}
/// Browser sign-in for every HTTP server of a plugin (MCP OAuth 2.1).
pub async fn sign_in(root: &Path, name: &str, open: impl Fn(&str) + Clone) -> Result<usize> {
    ensure!(valid_name(name), "That plugin name is not valid");
    let lock = lock_plugin_startup(root)?;
    let plugin = installed(root)?.into_iter().find(|plugin| plugin.name == name).context("That plugin is not installed")?;
    require_admitted(root, &plugin)?;
    let data = root.join("plugin-data").join(name);
    let servers = http_servers(root, name)?;
    drop(lock);
    ensure!(!servers.is_empty(), "This plugin has no servers that sign in");
    let admission = PluginAdmission::new(root, &plugin);
    for (server, url) in &servers {
        admission.check_configured()?;
        crate::mcp_oauth::sign_in(&data, server, url, open.clone()).await.with_context(|| format!("{server}"))?;
    }
    Ok(servers.len())
}
pub fn signed_in(root: &Path, name: &str) -> bool {
    let data = root.join("plugin-data").join(name);
    http_servers(root, name).is_ok_and(|s| !s.is_empty() && s.iter().all(|(n, _)| crate::mcp_oauth::token_path(&data, n).is_file()))
}

/// One `extensions.com.nousresearch.hermes.config_schema` field.
#[derive(Clone, Debug, PartialEq)]
pub struct Field { pub key: String, pub kind: String, pub description: String, pub default: String, pub secret: bool }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretState {
    Unset,
    Saved,
    Unreadable,
}

pub fn config_schema(root: &Path, name: &str) -> Vec<Field> {
    let Ok(bytes) = fs::read(dir(root).join(name).join("plugin.json")) else { return vec![] };
    let Ok(manifest) = serde_json::from_slice::<Value>(&bytes) else { return vec![] };
    manifest.pointer("/extensions/com.nousresearch.hermes/config_schema").and_then(Value::as_object).map(|schema| schema.iter().filter_map(|(key, spec)| {
        let spec = spec.as_object()?;
        let kind = spec.get("type").and_then(Value::as_str).unwrap_or("str").to_lowercase();
        let default = match spec.get("default") { Some(Value::String(s)) => s.clone(), Some(Value::Null) | None => String::new(), Some(v) => v.to_string() };
        let secret = spec.get("secret").and_then(Value::as_bool).unwrap_or(false) || ["key", "token", "secret", "password"].iter().any(|w| key.to_lowercase().contains(w));
        Some(Field { key: key.clone(), kind, description: spec.get("description").and_then(Value::as_str).unwrap_or_default().into(), default, secret })
    }).collect()).unwrap_or_default()
}

pub fn secret_states(root: &Path, name: &str) -> BTreeMap<String, SecretState> {
    let saved = saved_config(root, name);
    config_schema(root, name)
        .into_iter()
        .filter(|field| field.secret)
        .map(|field| {
            let state = match saved.get(&field.key).and_then(Value::as_str) {
                Some(text) if text.trim().is_empty() => SecretState::Unset,
                Some(text) => {
                    if crate::secret::unseal(text).is_ok() { SecretState::Saved } else { SecretState::Unreadable }
                }
                None => SecretState::Unset,
            };
            (field.key, state)
        })
        .collect()
}

fn parse_field_str(field: &Field, raw: &str) -> Result<Option<Value>> {
    let trimmed = raw.trim();
    if field.secret {
        return Ok((!trimmed.is_empty()).then(|| Value::String(raw.to_owned())));
    }
    match field.kind.as_str() {
        "bool" | "boolean" => {
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.eq_ignore_ascii_case("true") {
                Ok(Some(Value::Bool(true)))
            } else if trimmed.eq_ignore_ascii_case("false") {
                Ok(Some(Value::Bool(false)))
            } else {
                bail!("{}: expected true or false", field.key);
            }
        }
        "int" | "integer" => {
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<i64>()
                .map_err(|_| anyhow!("{}: expected an integer", field.key))?;
            Ok(Some(Value::Number(parsed.into())))
        }
        "float" | "number" => {
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .and_then(serde_json::Number::from_f64)
                .ok_or_else(|| anyhow!("{}: expected a number", field.key))?;
            Ok(Some(Value::Number(parsed)))
        }
        "list" | "array" => {
            if trimmed.is_empty() {
                return Ok(None);
            }
            let value: Value = serde_json::from_str(trimmed)
                .map_err(|_| anyhow!("{}: expected a valid JSON array", field.key))?;
            ensure!(value.is_array(), "{}: expected a JSON array", field.key);
            Ok(Some(value))
        }
        "dict" | "object" | "map" | "mapping" => {
            if trimmed.is_empty() {
                return Ok(None);
            }
            let value: Value = serde_json::from_str(trimmed)
                .map_err(|_| anyhow!("{}: expected a valid JSON object", field.key))?;
            ensure!(value.is_object(), "{}: expected a JSON object", field.key);
            Ok(Some(value))
        }
        _ => Ok(Some(Value::String(raw.to_owned()))),
    }
}

fn validate_field_value(field: &Field, value: &Value) -> Result<Option<Value>> {
    if field.secret {
        return match value {
            Value::Null => Ok(None),
            Value::String(text) => parse_field_str(field, text),
            _ => bail!("{}: expected a string", field.key),
        };
    }
    if value.is_null() {
        return Ok(None);
    }
    if let Some(raw) = value.as_str() {
        return parse_field_str(field, raw);
    }
    match field.kind.as_str() {
        "bool" | "boolean" => {
            ensure!(value.is_boolean(), "{}: expected true or false", field.key);
            Ok(Some(value.clone()))
        }
        "int" | "integer" => {
            ensure!(value.as_i64().is_some(), "{}: expected an integer", field.key);
            Ok(Some(value.clone()))
        }
        "float" | "number" => {
            ensure!(value.as_f64().is_some_and(f64::is_finite), "{}: expected a number", field.key);
            Ok(Some(value.clone()))
        }
        "list" | "array" => {
            ensure!(value.is_array(), "{}: expected a JSON array", field.key);
            Ok(Some(value.clone()))
        }
        "dict" | "object" | "map" | "mapping" => {
            ensure!(value.is_object(), "{}: expected a JSON object", field.key);
            Ok(Some(value.clone()))
        }
        "str" | "string" => bail!("{}: expected a string", field.key),
        _ => Ok(Some(value.clone())),
    }
}

/// Validate and coerce string form inputs against a plugin's declared `config_schema`.
pub fn parse_config_form(
    schema: &[Field],
    inputs: &BTreeMap<String, String>,
) -> Result<serde_json::Map<String, Value>> {
    let mut out = serde_json::Map::new();
    let by_key: BTreeMap<&str, &Field> = schema.iter().map(|f| (f.key.as_str(), f)).collect();
    for (key, raw) in inputs {
        if let Some(field) = by_key.get(key.as_str()) {
            if let Some(value) = parse_field_str(field, raw)? {
                out.insert(key.clone(), value);
            }
        } else {
            out.insert(key.clone(), Value::String(raw.clone()));
        }
    }
    Ok(out)
}

/// Validate and coerce a JSON settings map against a plugin's declared `config_schema`.
pub fn validate_config(
    schema: &[Field],
    values: &serde_json::Map<String, Value>,
) -> Result<serde_json::Map<String, Value>> {
    let mut out = serde_json::Map::new();
    let by_key: BTreeMap<&str, &Field> = schema.iter().map(|f| (f.key.as_str(), f)).collect();
    for (key, value) in values {
        if let Some(field) = by_key.get(key.as_str()) {
            if let Some(coerced) = validate_field_value(field, value)? {
                out.insert(key.clone(), coerced);
            }
        } else {
            out.insert(key.clone(), value.clone());
        }
    }
    Ok(out)
}

fn config_path(root: &Path, name: &str) -> PathBuf { root.join("plugin-data").join(name).join("config.json") }
fn saved_config(root: &Path, name: &str) -> serde_json::Map<String, Value> {
    fs::read(config_path(root, name)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}
/// A secret that cannot be opened right now is left out.
pub fn config(root: &Path, name: &str) -> serde_json::Map<String, Value> {
    open_config(saved_config(root, name))
}

fn open_config(values: serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    values.into_iter().filter_map(|(key, value)| match value.as_str() {
        Some(text) if crate::secret::is_sealed(text) => Some((key, crate::secret::unseal(text).ok()?.into())),
        _ => Some((key, value)),
    }).collect()
}
/// `expected` is the profile id the caller read when it opened this profile. A save into a deleted,
/// renamed or since-recreated profile is refused before its data folder can be created.
pub fn set_config(root: &Path, name: &str, values: &serde_json::Map<String, Value>, expected: Option<&str>) -> Result<()> {
    ensure!(valid_name(name), "That plugin name is not valid");
    crate::profile_home::ensure_live(root, expected)?;
    let schema = config_schema(root, name);
    let validated = validate_config(&schema, values)?;
    write_sealed_config(root, name, &schema, &validated, None)
}

/// Validate and save string form inputs (desktop UI or CLI), preserving any previously saved
/// secrets left blank unless explicitly listed in `cleared_secrets`.
pub fn save_config_form(
    root: &Path,
    name: &str,
    inputs: &BTreeMap<String, String>,
    cleared_secrets: &std::collections::BTreeSet<String>,
    expected: Option<&str>,
) -> Result<()> {
    ensure!(valid_name(name), "That plugin name is not valid");
    crate::profile_home::ensure_live(root, expected)?;
    let schema = config_schema(root, name);
    let validated = parse_config_form(&schema, inputs)?;
    write_sealed_config(root, name, &schema, &validated, Some(cleared_secrets))
}

fn same_effective_config(
    before: &serde_json::Map<String, Value>,
    after: &serde_json::Map<String, Value>,
    schema: &[Field],
) -> bool {
    let secret_keys: std::collections::BTreeSet<&str> = schema
        .iter()
        .filter(|field| field.secret)
        .map(|field| field.key.as_str())
        .collect();
    let keys: std::collections::BTreeSet<&str> =
        before.keys().chain(after.keys()).map(String::as_str).collect();

    for key in keys {
        if secret_keys.contains(key) {
            let effective = |value: Option<&Value>| -> Option<(u8, String)> {
                match value {
                    None => None,
                    Some(Value::String(text)) => {
                        Some(match crate::secret::unseal(text) {
                            Ok(plaintext) => (0, plaintext),
                            // Preserve unreadable ciphertext, and treat a different
                            // unreadable value as a real change rather than guessing.
                            Err(_) => (1, text.clone()),
                        })
                    }
                    Some(value) => Some((2, value.to_string())),
                }
            };
            if effective(before.get(key)) != effective(after.get(key)) {
                return false;
            }
        } else if before.get(key) != after.get(key) {
            return false;
        }
    }
    true
}

fn write_sealed_config(
    root: &Path,
    name: &str,
    schema: &[Field],
    validated: &serde_json::Map<String, Value>,
    cleared_secrets: Option<&std::collections::BTreeSet<String>>,
) -> Result<()> {
    let next_sealed = sealed_config(root, name, schema, validated, cleared_secrets)?;
    let before = saved_config(root, name);
    if !same_effective_config(&before, &next_sealed, schema) {
        crate::settings::ProfileSettings::invalidate_plugin_memory(root, name)?;
    }
    let path = config_path(root, name);
    fs::create_dir_all(path.parent().context("No data directory")?)?;
    let temp = tempfile::NamedTempFile::new_in(path.parent().context("No data directory")?)?;
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o600))?; }
    serde_json::to_writer_pretty(temp.as_file(), &next_sealed)?;
    temp.persist(path)?;
    Ok(())
}

/// `values` with the plugin's secrets encrypted. Blank secrets are never persisted; an unreadable
/// secret (and any untouched saved secret when saving a form) is preserved unless explicitly cleared.
fn sealed_config(
    root: &Path,
    name: &str,
    schema: &[Field],
    values: &serde_json::Map<String, Value>,
    cleared_secrets: Option<&std::collections::BTreeSet<String>>,
) -> Result<serde_json::Map<String, Value>> {
    let mut sealed = values.clone();
    let before = saved_config(root, name);
    for field in schema.iter().filter(|field| field.secret) {
        let cleared = cleared_secrets.is_some_and(|set| set.contains(&field.key));
        if cleared {
            sealed.remove(&field.key);
            continue;
        }
        match sealed.get(&field.key).and_then(Value::as_str).filter(|text| !text.trim().is_empty()) {
            Some(text) => {
                let unchanged = before
                    .get(&field.key)
                    .and_then(Value::as_str)
                    .filter(|existing| {
                        crate::secret::is_sealed(existing)
                            && crate::secret::unseal(existing).ok().as_deref() == Some(text)
                    });
                if let Some(existing) = unchanged {
                    sealed.insert(field.key.clone(), existing.into());
                } else {
                    let text = crate::secret::seal(root, text)?;
                    sealed.insert(field.key.clone(), text.into());
                }
            }
            None => {
                sealed.remove(&field.key);
                let preserve_existing = before.get(&field.key).and_then(Value::as_str).filter(|text| {
                    if text.trim().is_empty() {
                        return false;
                    }
                    if cleared_secrets.is_some() {
                        true
                    } else {
                        crate::secret::is_sealed(text) && crate::secret::unseal(text).is_err()
                    }
                });
                if let Some(existing) = preserve_existing {
                    // Older plugin configs may still contain plaintext secrets. A blank form
                    // field means "leave unchanged", not "write plaintext back to disk".
                    // Upgrade legacy values to sealed storage while preserving unreadable
                    // ciphertext verbatim so an unrelated settings edit cannot destroy it.
                    let kept = if crate::secret::is_sealed(existing) {
                        existing.to_owned()
                    } else {
                        crate::secret::seal(root, existing)?
                    };
                    sealed.insert(field.key.clone(), kept.into());
                }
            }
        }
    }
    Ok(sealed)
}
/// The pinned commit the catalog now offers differs from the installed one.
pub fn update_available(installed: &Installed, catalog_sha: &str) -> bool { !catalog_sha.is_empty() && !installed.sha.eq_ignore_ascii_case(catalog_sha) }

pub fn uninstall(root: &Path, name: &str) -> Result<()> {
    ensure!(valid_name(name), "That plugin name is not valid");
    let _lock = lock_installation(root)?;
    let mut list = installed(root)?;
    let plugin = list.iter_mut().find(|p| p.name == name).context("That plugin is not installed")?;
    plugin.enabled = false;
    plugin.revision = plugin.revision.saturating_add(1);
    crate::settings::ProfileSettings::invalidate_plugin_memory(root, name)?;
    save(root, &list)?;
    crate::skill_catalog::put_documents(root, &format!("plugin/{name}/"), vec![])?;
    remove_dir(&dir(root).join(name))?;
    list.retain(|p| p.name != name);
    save(root, &list)
}

/// Remove a folder. Windows refuses while a program works in it or has a library from it loaded,
/// so there this waits for the gateway to end the plugins it runs from the folder.
pub fn remove_dir(path: &Path) -> Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(if cfg!(windows) { 20 } else { 0 });
    loop {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(250)),
            Err(error) => return Err(error).with_context(|| format!("Could not remove {}. Close anything that uses it and try again", path.display())),
        }
    }
}

/// The previous checkout stays available until the replacement is published.
struct Replaced { target: PathBuf, backup: Option<tempfile::TempDir>, replaced: bool, finished: bool }
impl Replaced {
    fn keep(mut self) {
        self.finished = true;
    }

    fn restore(&mut self) -> Result<()> {
        self.finished = true;
        let result = (|| -> Result<()> {
            if self.replaced {
                remove_dir(&self.target)?;
            }
            if let Some(backup) = &self.backup {
                fs::rename(backup.path().join("checkout"), &self.target)?;
            }
            Ok(())
        })();
        if let (Err(error), Some(backup)) = (&result, self.backup.take()) {
            let path = backup.keep();
            bail!("Could not restore the plugin checkout from {}: {error:#}", path.display());
        }
        result
    }
}
impl Drop for Replaced {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.restore();
        }
    }
}

fn stage_tree(source: &Path, parent: &Path) -> Result<tempfile::TempDir> {
    fs::create_dir_all(parent)?;
    let checkout = tempfile::Builder::new().prefix(".checkout-").tempdir_in(parent)?;
    copy_tree(source, checkout.path()).context("Could not materialize the pinned plugin checkout")?;
    Ok(checkout)
}

fn replace_tree(incoming: &Path, target: &Path) -> Result<Replaced> {
    let parent = target.parent().context("Invalid plugin folder")?;
    let backup = if target.try_exists()? {
        let dir = tempfile::Builder::new().prefix(".previous-").tempdir_in(parent)?;
        let retired = dir.path().join("checkout");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(if cfg!(windows) { 20 } else { 0 });
        loop {
            match fs::rename(target, &retired) {
                Ok(()) => break,
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(250)),
                Err(error) => return Err(error).with_context(|| format!("Could not move the previous plugin checkout at {}", target.display())),
            }
        }
        Some(dir)
    } else {
        None
    };
    let mut replaced = Replaced { target: target.to_path_buf(), backup, replaced: false, finished: false };
    if let Err(error) = fs::rename(incoming, target) {
        replaced.restore().with_context(|| format!("The plugin update could not be published: {error}"))?;
        return Err(error).context("Could not publish the plugin update");
    }
    replaced.replaced = true;
    Ok(replaced)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if entry.file_name() == ".git" || kind.is_symlink() { continue; }
        let dest = to.join(entry.file_name());
        if kind.is_dir() { copy_tree(&entry.path(), &dest)?; } else if kind.is_file() { fs::copy(entry.path(), dest)?; }
    }
    Ok(())
}

// ---------------------------------------------------------------- package
#[derive(Debug)]
enum Server { Http { url: String, headers: Vec<(String, String)> }, Stdio { command: String, args: Vec<String>, env: Vec<(String, String)>, cwd: Option<String> }, Python }

const BRIDGE: &str = include_str!("../assets/python_plugin_bridge.py");

/// hermes-python-host, next to the running executable (Hermes.app/Contents/MacOS, the Linux
/// bin directory, the Windows install folder); for tests, the profile directory above the
/// test binary (target/debug/deps/, or target/debug/build/<crate>/<hash>/out/). An explicit
/// `HERMES_PYTHON_HOST` wins, so a test copy can point at the workspace's built host.
pub fn python_host() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("HERMES_PYTHON_HOST") {
        let configured = PathBuf::from(configured);
        if configured.is_file() {
            return Some(configured);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let name = format!("hermes-python-host{}", std::env::consts::EXE_SUFFIX);
    let depth = if cfg!(debug_assertions) { 5 } else { 1 };
    exe.ancestors().skip(1).take(depth).map(|dir| dir.join(&name)).find(|p| p.is_file())
}

/// The installed Hermes Python agent: (interpreter, hermes-agent checkout). The `hermes`
/// launcher on PATH names both (`exec <python> -I -c '... sys.path.insert(0, <root>)'`),
/// possibly behind one `exec <launcher> "$@"` hop.
pub fn python_hermes() -> Option<(PathBuf, PathBuf)> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    let mut candidates: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).map(|d| d.join("hermes")).collect()).unwrap_or_default();
    if let Some(home) = &home { candidates.push(home.join(".local/bin/hermes")); }
    let exec = regex::Regex::new(r#"(?m)^exec (\S+) "\$@""#).ok()?;
    let python = regex::Regex::new(r#"exec (\S*python[0-9.]*) -I -c"#).ok()?;
    let root = regex::Regex::new(r#"sys\.path\.insert\(0, '"'"'(.+?)'"'"'\)"#).ok()?;
    for start in candidates.into_iter().filter(|c| c.is_file()) {
        let mut launcher = start;
        for _ in 0..3 {
            let Ok(text) = fs::read_to_string(&launcher) else { break };
            if let (Some(py), Some(agent)) = (python.captures(&text), root.captures(&text)) {
                let (py, agent) = (PathBuf::from(&py[1]), PathBuf::from(&agent[1]));
                if py.is_file() && agent.join("hermes_cli").is_dir() { return Some((py, agent)); }
                break;
            }
            match exec.captures(&text) { Some(next) => launcher = PathBuf::from(&next[1]), None => break }
        }
    }
    let agent = home?.join(".hermes/hermes-agent");
    [".venv/bin/python", "venv/bin/python", ".venv/Scripts/python.exe"].iter().map(|p| agent.join(p)).find(|p| p.is_file()).map(|py| (py, agent))
}

/// `name:` / `version:` / `description:` from a plugin.yaml (flat scalars only).
fn yaml_field(text: &str, key: &str) -> String {
    text.lines().find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(':'))).map(|v| v.trim().trim_matches(['"', '\'']).to_owned()).unwrap_or_default()
}
struct Package { name: String, version: String, description: String, skills: Vec<(String, String)>, servers: std::collections::BTreeMap<String, Server>, python_dependencies: Vec<String> }

/// A plugin.yaml list (`key: [a, b]` or `key:` then `- a` lines) of requirement strings.
fn yaml_list(text: &str, key: &str) -> Vec<String> {
    let clean = |v: &str| v.trim().trim_matches(['"', '\'']).to_owned();
    let mut lines = text.lines();
    let Some(rest) = lines.find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix(':'))) else { return vec![] };
    let rest = rest.trim();
    let items: Vec<String> = if let Some(inline) = rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        // Split on commas outside quotes: "pkg>=1,<2" is one requirement.
        let (mut items, mut current, mut quote) = (vec![], String::new(), None);
        for c in inline.chars() {
            match (c, quote) {
                ('"' | '\'', None) => quote = Some(c),
                (q, Some(open)) if q == open => quote = None,
                (',', None) => items.push(std::mem::take(&mut current).trim().to_owned()),
                _ => current.push(c),
            }
        }
        items.push(current.trim().to_owned());
        items
    } else {
        lines.take_while(|l| l.trim().is_empty() || l.starts_with([' ', '\t', '-'])).filter_map(|l| l.trim().strip_prefix('-').map(clean)).collect()
    };
    // A leading '-' would be a pip option (--index-url, -e), not a requirement.
    items.into_iter().filter(|r| !r.is_empty() && !r.starts_with('-') && !r.contains('\0')).collect()
}

fn package_skills(root: &Path) -> Vec<(String, String)> {
    let mut skills = vec![];
    if let Ok(children) = fs::read_dir(root.join("skills")) {
        let mut children: Vec<_> = children.flatten().collect();
        children.sort_by_key(|c| c.file_name());
        for child in children {
            let skill = child.file_name().to_string_lossy().into_owned();
            let path = child.path().join("SKILL.md");
            if child.file_type().is_ok_and(|t| t.is_dir()) && !fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink())
                && let Ok(doc) = fs::read_to_string(&path) && doc.len() <= 512 * 1024 { skills.push((skill, doc)); }
        }
    }
    skills
}

fn read_package(root: &Path) -> Result<Package> {
    let manifest_path = root.join("plugin.json");
    if !manifest_path.is_file() {
        let yaml = ["plugin.yaml", "plugin.yml"].iter().map(|f| root.join(f)).find(|f| f.is_file());
        let Some(yaml) = yaml else { bail!("This repository has no plugin.json or plugin.yaml at the pinned commit") };
        ensure!(root.join("__init__.py").is_file(), "This Python plugin has no __init__.py");
        let text = fs::read_to_string(&yaml)?;
        let name = yaml_field(&text, "name");
        ensure!(valid_name(&name.replace('_', "-")), "plugin.yaml has no valid name");
        let mut servers = std::collections::BTreeMap::new();
        servers.insert("python".to_owned(), Server::Python);
        let mut python_dependencies = yaml_list(&text, "python_dependencies");
        python_dependencies.extend(yaml_list(&text, "pip_dependencies"));
        return Ok(Package { name, version: yaml_field(&text, "version"), description: yaml_field(&text, "description"), skills: package_skills(root), servers, python_dependencies });
    }
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?).context("plugin.json is not valid JSON")?;
    if let Some(schema) = manifest["$schema"].as_str() { ensure!(schema == PLUGIN_SCHEMA, "plugin.json declares an unsupported schema"); }
    let name = manifest["name"].as_str().filter(|n| valid_name(n)).context("plugin.json has no valid name")?.to_owned();
    let skills = package_skills(root);
    let mut servers = std::collections::BTreeMap::new();
    if let Ok(bytes) = fs::read(root.join("mcp.json")) {
        let config: Value = serde_json::from_slice(&bytes).context("mcp.json is not valid JSON")?;
        ensure!(config["$schema"].as_str().is_none_or(|s| s == MCP_SCHEMA), "mcp.json declares an unsupported schema");
        for (server, spec) in config["mcpServers"].as_object().context("mcp.json has no mcpServers")? {
            let strings = |v: &Value| v.as_object().map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()).unwrap_or_default();
            let parsed = match spec["type"].as_str() {
                Some("streamable-http") => Server::Http { url: spec["url"].as_str().context("A server has no url")?.to_owned(), headers: strings(&spec["headers"]) },
                Some("stdio") => {
                    let command = spec["command"].as_str().filter(|c| !c.is_empty() && !c.contains('\0')).context("A stdio server has no command")?.to_owned();
                    ensure!(command.starts_with("./") || !(command.contains('/') || command.contains('\\') || command.contains(char::is_whitespace)), "A stdio command must be a bare executable or begin with ./");
                    let env: Vec<(String, String)> = strings(&spec["env"]);
                    ensure!(!env.iter().any(|(k, _)| k == "PLUGIN_ROOT" || k == "PLUGIN_DATA"), "PLUGIN_ROOT and PLUGIN_DATA are reserved");
                    Server::Stdio { command, args: spec["args"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
                        env, cwd: spec["cwd"].as_str().map(str::to_owned) }
                }
                _ => continue, // sse and unknown types are not portable
            };
            servers.insert(server.clone(), parsed);
        }
    }
    Ok(Package { name, version: manifest["version"].as_str().unwrap_or_default().to_owned(), description: manifest["description"].as_str().unwrap_or_default().to_owned(), skills, servers, python_dependencies: vec![] })
}

/// The server's usual prefix, unless an earlier server already has it: two plugins may both name a
/// server `github`, and the name is cut to 20 characters. A taken prefix gets a suffix from the
/// plugin and server names, so every tool name reaches the server that offered it.
fn unique_prefix(taken: &mut std::collections::BTreeSet<String>, plugin: &str, server: &str) -> String {
    let usual = prefix(server);
    if taken.insert(usual.clone()) {
        return usual;
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, format!("{plugin}/{server}").as_bytes());
    let suffix: String = digest.as_ref().iter().take(3).map(|byte| format!("{byte:02x}")).collect();
    let unique = format!("{usual}_{suffix}");
    taken.insert(unique.clone());
    unique
}

fn prefix(server: &str) -> String {
    let clean: String = server.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).take(20).collect();
    format!("mcp_{clean}")
}

fn tool_owner(id: &str, server: &str, sha: &str, revision: u64, config: Option<&str>) -> String {
    crate::prompt_snapshot::identity(&["plugin", id, server, sha, &revision.to_string(), config.unwrap_or_default()])
}

fn tool_install_is_current(root: &Path, expected: &Installed) -> bool {
    installed(root).is_ok_and(|entries| entries.iter().any(|current| {
        current.name == expected.name && current.enabled && current.sha == expected.sha
            && current.revision == expected.revision
            && current.python_package_generation == expected.python_package_generation
    }))
}

fn read_tool_config(root: &Path, id: &str) -> std::io::Result<Option<Vec<u8>>> {
    match fs::read(config_path(root, id)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn tool_config_digest(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn tool_config_stamp(root: &Path, id: &str) -> std::io::Result<Option<String>> {
    Ok(read_tool_config(root, id)?.as_deref().map(tool_config_digest))
}

#[cfg(test)]
async fn connect_all(root: &Path) -> (Vec<Mcp>, Vec<String>) {
    PluginRuntime::new(root.to_path_buf(), None).tool_connections().await
}

/// Connect Agent Plugins v1 servers. Embedded Python has its own profile-owned activation.
/// `reserved`: prefixes already used by Python plugin tools, which a server must not share.
async fn connect_mcp(root: &Path, reserved: std::collections::BTreeSet<String>) -> (Vec<Mcp>, Vec<String>) {
    let (mut live, mut errors) = (vec![], vec![]);
    let mut prefixes = reserved;
    for plugin in installed(root).unwrap_or_default().into_iter().filter(|p| p.enabled && !p.servers.is_empty() && !p.servers.iter().any(|kind| kind == "python") && valid_name(&p.name)) {
        let admission = PluginAdmission::new(root, &plugin);
        let plugin_root = dir(root).join(&plugin.name);
        let data = root.join("plugin-data").join(&plugin.name);
        let snapshot = (|| -> Result<_> {
            let _lock = lock_plugin_startup(root)?;
            admission.verify()?;
            let bytes = read_tool_config(root, &plugin.name)?;
            let stamp = bytes.as_deref().map(tool_config_digest);
            let values = open_config(bytes.as_deref()
                .and_then(|bytes| serde_json::from_slice(bytes).ok())
                .unwrap_or_default());
            Ok((read_package(&plugin_root)?, values, config_schema(root, &plugin.name), stamp))
        })();
        let (package, values, defaults, config_stamp) = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => { errors.push(format!("{}: {error:#}", plugin.title)); continue }
        };
        let setting = |key: &str| values.get(key).map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_owned)).or_else(|| defaults.iter().find(|f| f.key == key).map(|f| f.default.clone())).unwrap_or_default();
        let expand = |v: &str| {
            let mut out = v.replace("${PLUGIN_ROOT}", &plugin_root.to_string_lossy()).replace("${PLUGIN_DATA}", &data.to_string_lossy());
            for field in &defaults { out = out.replace(&format!("${{config.{}}}", field.key), &setting(&field.key)); }
            out
        };
        let config_env: Vec<(String, String)> = defaults.iter().map(|f| (format!("PLUGIN_CONFIG_{}", f.key.to_uppercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_")), setting(&f.key))).collect();
        for (name, server) in package.servers {
            let prefix = unique_prefix(&mut prefixes, &plugin.name, &name);
            let mut oauth = None;
            let connected = match server {
                Server::Http { url, headers } => {
                    let (url, headers) = (expand(&url), headers.into_iter().map(|(k, v)| (k, expand(&v))).collect());
                    if let Err(error) = admission.check() {
                        errors.push(format!("{} › {name}: {error:#}", plugin.title));
                        continue;
                    }
                    let grant = match crate::mcp_oauth::authorization(&data, &name).await {
                        Ok(Some(grant)) => Some(grant),
                        Ok(None) if !crate::mcp_oauth::token_path(&data, &name).exists() => None,
                        _ => {
                            errors.push(format!("{} › {name}: needs sign-in (Capabilities › Plugins › Sign in)", plugin.title));
                            continue;
                        }
                    };
                    let token = grant.as_ref().map(|grant| grant.bearer.clone());
                    oauth = Some(grant);
                    let result = Mcp::connect_installed_http(&url, token, headers, &prefix, admission.clone()).await;
                    if let Err(e) = &result && format!("{e:#}").contains("401") { errors.push(format!("{} › {name}: needs sign-in (Capabilities › Plugins › Sign in)", plugin.title)); continue }
                    result
                }
                Server::Python => continue,
                Server::Stdio { command, args, mut env, cwd } => {
                    let command = match command.strip_prefix("./") { Some(rel) => match inside(&plugin_root, rel) { Some(p) => p.to_string_lossy().into_owned(), None => { errors.push(format!("{name}: bad command path")); continue } }, None => command };
                    let cwd = match cwd { Some(c) => PathBuf::from(expand(&c)), None => plugin_root.clone() };
                    let scoped = cwd.canonicalize().ok().is_some_and(|c| c.starts_with(plugin_root.canonicalize().unwrap_or_default()) || c.starts_with(data.canonicalize().unwrap_or_default()));
                    if !scoped { errors.push(format!("{name}: cwd must stay inside the plugin")); continue }
                    env.iter_mut().for_each(|(_, v)| *v = expand(v));
                    env.extend(config_env.iter().cloned());
                    env.push(("PLUGIN_ROOT".into(), plugin_root.to_string_lossy().into_owned()));
                    env.push(("PLUGIN_DATA".into(), data.to_string_lossy().into_owned()));
                    async {
                        let _lock = lock_plugin_startup(root)?;
                        Mcp::connect_installed_stdio(
                            Stdio { command, args: args.iter().map(|a| expand(a)).collect(), env, cwd },
                            &prefix, admission.clone(),
                        ).await
                    }.await
                }
            };
            match connected {
                Ok(mcp) => {
                    let stamp = config_stamp.clone();
                    let owner = tool_owner(&plugin.name, &name, &plugin.sha, plugin.revision,
                        stamp.as_deref());
                    let owner = if let Some(Some(grant)) = &oauth {
                        crate::prompt_snapshot::identity(&[&owner, &grant.identity])
                    } else {
                        owner
                    };
                    let plugin = plugin.clone();
                    live.push(mcp.bound(root, owner, move |root, _| {
                        tool_install_is_current(root, &plugin)
                            && tool_config_stamp(root, &plugin.name).is_ok_and(|actual| actual == stamp)
                            && oauth.as_ref().is_none_or(|expected| {
                                let data = root.join("plugin-data").join(&plugin.name);
                                crate::mcp_oauth::current_authorization(&data, &name).is_ok_and(|current| current == *expected)
                            })
                    }));
                }
                Err(e) => errors.push(format!("{} › {name}: {e:#}", plugin.title)),
            }
        }
    }
    (live, errors)
}

/// The plugin's environment, bound to the profile that opened it: without `HERMES_HOME` and
/// `HERMES_PROFILE_NAME` the installed agent falls back to the default profile's data.
fn bridge_env(plugin_root: &Path, data: &Path, config_env: &[(String, String)], (home, name): (&Path, &str)) -> Vec<(String, String)> {
    let mut env = config_env.to_vec();
    env.extend([
        ("PLUGIN_ROOT".into(), plugin_root.to_string_lossy().into_owned()),
        ("PLUGIN_DATA".into(), data.to_string_lossy().into_owned()),
        ("HERMES_HOME".into(), home.to_string_lossy().into_owned()),
        ("HERMES_PROFILE_NAME".into(), name.to_owned()),
    ]);
    env
}

/// The installed-agent compatibility path serves legacy tools.
async fn connect_python_bridge(plugin_root: &Path, data: &Path, packages: &Path, config_env: &[(String, String)], profile: (&Path, &str), prefix: &str, admission: PluginAdmission) -> Result<Mcp> {
    let env = bridge_env(plugin_root, data, config_env, profile);
    let (python, agent) = python_hermes().context("The installed Hermes agent is unavailable")?;
    let bridge = data.join("python_plugin_bridge.py");
    if fs::read_to_string(&bridge).ok().as_deref() != Some(BRIDGE) { fs::create_dir_all(data)?; fs::write(&bridge, BRIDGE)?; }
    let args = vec!["-I".to_owned(), "-B".to_owned(), bridge.to_string_lossy().into_owned(), agent.to_string_lossy().into_owned(), plugin_root.to_string_lossy().into_owned(), packages.to_string_lossy().into_owned()];
    Mcp::connect_installed_stdio(Stdio { command: python.to_string_lossy().into_owned(), args, env, cwd: plugin_root.to_path_buf() }, prefix, admission).await
        .context("Installed Hermes agent tool bridge failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_legacy_bridge_runs_in_the_profile_that_opened_it() {
        let config = vec![("PLUGIN_SETTING".to_owned(), "1".to_owned())];
        let env = bridge_env(Path::new("/p/plugins/x"), Path::new("/p/plugin-data/x"), &config, (Path::new("/p"), "work"));
        let get = |key: &str| env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        assert_eq!((get("HERMES_HOME"), get("HERMES_PROFILE_NAME")), (Some("/p"), Some("work")));
        assert_eq!(get("PLUGIN_SETTING"), Some("1"));
    }

    #[test]
    fn servers_from_two_plugins_never_share_a_tool_prefix() {
        let mut taken = std::collections::BTreeSet::new();
        let first = unique_prefix(&mut taken, "issues", "github");
        let second = unique_prefix(&mut taken, "reviews", "github");
        let long = unique_prefix(&mut taken, "a", "a-very-long-server-name-one");
        let truncated = unique_prefix(&mut taken, "b", "a-very-long-server-name-two");
        assert_eq!(first, "mcp_github", "the first keeps the usual name");
        assert_ne!(first, second);
        assert_ne!(long, truncated, "names cut to the same 20 characters still differ");
        // A Python plugin named like a server keeps its prefix; the server takes another.
        let mut taken = std::collections::BTreeSet::from([prefix("github")]);
        assert_ne!(unique_prefix(&mut taken, "issues", "github"), prefix("github"));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_update_copy_leaves_the_installed_plugin_working() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (installed, update) = (dir.path().join("plugins/notes"), dir.path().join("update"));
        fs::create_dir_all(&installed).unwrap();
        fs::write(installed.join("plugin.json"), "working").unwrap();
        fs::create_dir(&update).unwrap();
        fs::write(update.join("plugin.json"), "new").unwrap();
        fs::write(update.join("unreadable.py"), "x").unwrap();
        let replace = || {
            let checkout = stage_tree(&update, installed.parent().unwrap())?;
            replace_tree(checkout.path(), &installed)
        };
        fs::set_permissions(update.join("unreadable.py"), fs::Permissions::from_mode(0o000)).unwrap();
        assert!(replace().is_err());
        assert_eq!(fs::read_to_string(installed.join("plugin.json")).unwrap(), "working");
        assert_eq!(fs::read_dir(dir.path().join("plugins")).unwrap().count(), 1, "no staging copy is left");

        fs::set_permissions(update.join("unreadable.py"), fs::Permissions::from_mode(0o644)).unwrap();
        // Publishing fails after the swap (here the update is dropped): the working copy comes back.
        drop(replace().unwrap());
        assert_eq!(fs::read_to_string(installed.join("plugin.json")).unwrap(), "working");
        assert_eq!(fs::read_dir(dir.path().join("plugins")).unwrap().count(), 1);
        replace().unwrap().keep();
        assert_eq!(fs::read_to_string(installed.join("plugin.json")).unwrap(), "new");
        assert_eq!(fs::read_dir(dir.path().join("plugins")).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn installation_guards_unlock_while_duplicate_file_references_remain_open() {
        let fixture = tempfile::tempdir().unwrap();
        fs::create_dir(dir(fixture.path())).unwrap();
        let writer = lock_installation(fixture.path()).unwrap();
        let _writer_reference = writer.0.try_clone().unwrap();
        assert!(lock_plugin_startup(fixture.path()).is_err());
        assert!(lock_installation(fixture.path()).is_err());
        drop(writer);

        let first = lock_plugin_startup(fixture.path()).unwrap();
        let _reader_reference = first.0.try_clone().unwrap();
        let second = lock_plugin_startup(fixture.path()).unwrap();
        assert!(lock_installation(fixture.path()).is_err());
        drop(first);
        assert!(lock_installation(fixture.path()).is_err());
        drop(second);
        let _writer = lock_installation(fixture.path()).unwrap();
    }

    #[test]
    fn a_released_fence_frees_the_profile_even_while_another_handle_shares_it() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("profiles/work");
        fs::create_dir_all(&home).unwrap();
        let deleting = lock_profile_plugin_deletion(&home).unwrap().unwrap();
        // A program being started shares open files until it runs.
        let shared_by_child = deleting.0.try_clone().unwrap();
        drop(deleting);
        assert!(lock_profile_plugin_install(&home).is_ok(), "the fence is released when dropped");
        drop(shared_by_child);
    }

    #[test]
    fn profile_deletion_and_nested_bot_install_share_canonical_fences() {
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().join("profiles/work");
        let bot = home.join("profiles/bot");
        fs::create_dir_all(&bot).unwrap();
        let home = home.canonicalize().unwrap();
        let bot = bot.canonicalize().unwrap();
        let alias = bot.join("..").join("bot");
        let installation = lock_profile_plugin_install(&alias.canonicalize().unwrap()).unwrap();
        assert!(lock_profile_plugin_deletion(&alias).is_err());
        assert!(lock_profile_plugin_deletion(&home).is_err());
        drop(installation);

        let deleting = lock_profile_plugin_deletion(&home).unwrap().unwrap();
        assert!(lock_profile_plugin_install(&bot).is_err());
        assert!(!bot.join("plugins").exists());

        // A second installer may have canonicalized this name before deletion
        // but must not recreate it after the deletion fence is released.
        let empty_profile = fixture.path().join("profiles/empty");
        fs::create_dir(&empty_profile).unwrap();
        let empty_profile = empty_profile.canonicalize().unwrap();
        fs::remove_dir(&empty_profile).unwrap();
        assert!(lock_profile_plugin_install(&empty_profile).is_err());
        assert!(!empty_profile.exists());
        let retry = lock_profile_plugin_deletion(&empty_profile).unwrap().unwrap();
        assert!(lock_profile_plugin_deletion(&empty_profile).is_err());
        drop(retry);
        assert!(!empty_profile.exists());
        drop(deleting);
    }

    #[test]
    fn python_updates_stage_a_new_package_generation_without_touching_loaded_files() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("profile");
        let source = fixture.path().join("checkout");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("plugin.yaml"), "name: fixture\npython_dependencies: [local-fixture]\n").unwrap();
        fs::write(source.join("__init__.py"), "new checkout").unwrap();

        let data = root.join("plugin-data/fixture");
        let legacy = data.join(python_packages::LEGACY);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(data.join("config.json"), r#"{"keep":true}"#).unwrap();
        let native = legacy.join("native.pyd");
        fs::write(&native, "old native image").unwrap();
        let installed_checkout = dir(&root).join("fixture");
        fs::create_dir_all(&installed_checkout).unwrap();
        fs::write(installed_checkout.join("__init__.py"), "old checkout").unwrap();
        let old = Installed {
            name: "fixture".into(),
            enabled: true,
            servers: vec!["python".into()],
            revision: 3,
            ..Default::default()
        };
        save(&root, &[old.clone()]).unwrap();
        let reopened = installed(&root).unwrap().remove(0);
        assert_eq!(reopened.python_package_generation, None);
        assert_eq!(python_packages::selected(&data, None).unwrap(), legacy);

        // Windows denies writes and deletion while this synthetic native
        // image is open, like a .pyd mapped by another process.
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(0);
        }
        let held = options.open(&native).unwrap();
        #[cfg(windows)]
        assert!(fs::OpenOptions::new().write(true).open(&native).is_err());

        let entry = CatalogEntry {
            name: "fixture".into(), sha: "a".repeat(40),
            repo: "https://example.test/fixtures/plugins".into(), ..Default::default()
        };
        write_policy(&root, &PluginPolicy {
            dependency_approvals: vec![DependencyApproval {
                name: entry.name.clone(),
                source: PluginSource::from_catalog(&entry).unwrap(),
                requirements: vec!["local-fixture".into()],
            }],
            ..Default::default()
        }).unwrap();
        let mut failed_stage = PathBuf::new();
        let result = install_checkout(&root, &entry, &source, None, |stage, _| {
            failed_stage = stage.to_owned();
            fs::write(stage.join("native.pyd"), "partial install")?;
            bail!("synthetic dependency failure")
        });
        assert!(result.is_err());
        assert!(!failed_stage.exists());
        assert_eq!(installed(&root).unwrap(), vec![old]);
        assert_eq!(fs::read_to_string(installed_checkout.join("__init__.py")).unwrap(), "old checkout");

        let missing = install_checkout(&root, &entry, &source, None, |stage, _| {
            fs::remove_dir(stage)?;
            Ok(())
        });
        assert!(missing.is_err());
        assert_eq!(installed(&root).unwrap()[0].revision, 3);
        assert_eq!(fs::read_to_string(installed_checkout.join("__init__.py")).unwrap(), "old checkout");

        let first = std::thread::scope(|threads| {
            let startup = lock_plugin_startup(&root).unwrap();
            let (staged, stage_ready) = std::sync::mpsc::channel();
            let (finished, published) = std::sync::mpsc::channel();
            let (root, entry, source, legacy) = (&root, &entry, &source, &legacy);
            let installer = threads.spawn(move || {
                let result = install_checkout(root, entry, source, None, |stage, requirements| {
                    assert_eq!(requirements, ["local-fixture"]);
                    assert_ne!(stage, legacy);
                    fs::write(stage.join("native.pyd"), "new native image")?;
                    staged.send(()).unwrap();
                    Ok(())
                });
                finished.send(result).unwrap();
            });
            stage_ready.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert!(matches!(
                published.recv_timeout(std::time::Duration::from_millis(100)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            drop(startup);
            let first = published.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
            installer.join().unwrap();
            first
        });
        assert_eq!(first.revision, 4);
        assert_eq!(installed(&root).unwrap(), vec![first.clone()]);
        let first_path = python_packages::selected(&data, first.python_package_generation.as_deref()).unwrap();
        assert_eq!(fs::read_to_string(first_path.join("native.pyd")).unwrap(), "new native image");
        drop(held);
        assert_eq!(fs::read_to_string(&native).unwrap(), "old native image");

        let held = options.open(first_path.join("native.pyd")).unwrap();
        fs::write(source.join("plugin.yaml"), "name: fixture\n").unwrap();
        let second_entry = CatalogEntry { sha: "b".repeat(40), ..entry };
        let second = install_checkout(&root, &second_entry, &source, None, |_, _| {
            panic!("a plugin without dependencies does not run the package installer")
        }).unwrap();
        let second_path = python_packages::selected(&data, second.python_package_generation.as_deref()).unwrap();
        assert_ne!(second_path, first_path);
        assert_eq!(fs::read_dir(second_path).unwrap().count(), 0);
        assert!(first_path.is_dir());
        assert_eq!(config(&root, "fixture")["keep"], true);
        drop(held);
        assert_eq!(fs::read_to_string(first_path.join("native.pyd")).unwrap(), "new native image");
        assert!(python_packages::selected(&data, Some("../python-packages")).is_err());
        assert!(python_packages::selected(&data, Some("generation-0000000000000000")).is_err());
    }

    #[test]
    fn reads_agent_plugin_packages_and_python_ones() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        fs::create_dir_all(pkg.join("skills/safe-tx")).unwrap();
        fs::write(pkg.join("plugin.json"), format!(r#"{{"$schema":"{PLUGIN_SCHEMA}","name":"aave-mcp","version":"1.0.0","description":"Aave"}}"#)).unwrap();
        fs::write(pkg.join("skills/safe-tx/SKILL.md"), "---\nname: safe-tx\ndescription: Safe transactions\n---\nBody").unwrap();
        fs::write(pkg.join("mcp.json"), format!(r#"{{"$schema":"{MCP_SCHEMA}","mcpServers":{{"aave":{{"type":"streamable-http","url":"https://mcp.aave.com"}},"local":{{"type":"stdio","command":"./bin/server","args":["${{PLUGIN_DATA}}"]}},"old":{{"type":"sse","url":"https://x"}}}}}}"#)).unwrap();
        let package = read_package(&pkg).unwrap();
        assert_eq!(package.name, "aave-mcp");
        assert_eq!(package.skills[0].0, "safe-tx");
        assert_eq!(package.servers.keys().collect::<Vec<_>>(), ["aave", "local"], "sse is not portable");
        // Commands must be bare or package-relative.
        fs::write(pkg.join("mcp.json"), r#"{"mcpServers":{"x":{"type":"stdio","command":"/bin/sh"}}}"#).unwrap();
        assert!(read_package(&pkg).is_err());
        let py = dir.path().join("py");
        fs::create_dir_all(&py).unwrap();
        fs::write(py.join("plugin.yaml"), "name: hello_py\nversion: 0.2.0\n").unwrap();
        assert!(format!("{:#}", read_package(&py).err().unwrap()).contains("__init__.py"));
        fs::write(py.join("__init__.py"), "def register(ctx): pass\n").unwrap();
        let package = read_package(&py).unwrap();
        assert_eq!((package.name.as_str(), package.version.as_str()), ("hello_py", "0.2.0"));
        assert_eq!(package.servers.keys().collect::<Vec<_>>(), ["python"]);
        assert!(inside(&pkg, "../etc").is_none() && inside(&pkg, "/etc").is_none() && inside(&pkg, "plugins/mcp").is_some());
        assert!(!valid_name("../x") && valid_name("aave-mcp"));
    }
    #[tokio::test]
    async fn an_enabled_plugin_runs_its_stdio_server_and_a_disabled_one_does_not() {
        let root = tempfile::tempdir().unwrap();
        let pkg = root.path().join("plugins/echo-kit");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("plugin.json"), r#"{"name":"echo-kit","version":"0.1.0"}"#).unwrap();
        let python = if cfg!(windows) { "python" } else { "python3" };
        let manifest = serde_json::json!({"mcpServers":{"echo":{"type":"stdio","command":python,"args":["${PLUGIN_ROOT}/server.py"]}}});
        fs::write(pkg.join("mcp.json"), manifest.to_string()).unwrap();
        fs::write(pkg.join("server.py"), r#"
import json, sys, os
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    r = {"initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}},
         "tools/list": {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]},
         "tools/call": {"content": [{"type": "text", "text": m.get("params", {}).get("arguments", {}).get("v", "") + "|" + os.path.basename(os.environ["PLUGIN_DATA"])}]}}[m["method"]]
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#).unwrap();
        fs::create_dir_all(root.path().join("plugin-data/echo-kit")).unwrap();
        let mut record = stamp_fixture(root.path(), Installed {
            name: "echo-kit".into(), title: "Echo".into(), enabled: true, servers: vec!["echo".into()], ..Default::default()
        });
        save(root.path(), std::slice::from_ref(&record)).unwrap();
        let (mut live, errors) = connect_all(root.path()).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(live[0].contains("mcp_echo__echo"));
        let reply = live[0].call("mcp_echo__echo", &serde_json::json!({"v": "hi"})).await.unwrap();
        assert_eq!(reply["content"][0]["text"], "hi|echo-kit");
        live[0].close().await;
        record.enabled = false;
        save(root.path(), &[record]).unwrap();
        assert!(connect_all(root.path()).await.0.is_empty());
    }
    #[test]
    fn reads_python_dependencies_from_plugin_yaml() {
        let yaml = "name: x\npython_dependencies:\n  - httpx>=0.27,<1\n  - \"rich\"\n  - --index-url=https://evil\nversion: 1\npip_dependencies: ['a; python_version > \"3.10\"', b]\n";
        assert_eq!(yaml_list(yaml, "python_dependencies"), ["httpx>=0.27,<1", "rich"], "pip options are not requirements");
        assert_eq!(yaml_list(yaml, "pip_dependencies"), ["a; python_version > \"3.10\"", "b"]);
        assert!(yaml_list(yaml, "requires_env").is_empty());
    }

    const SHOUT: &str = r#"
import json

def _shout(args, **_):
    return json.dumps({"text": str(args.get("text", "")).upper() + "!"})

def _no_secrets(tool_name, args, **_):
    if "secret" in json.dumps(args):
        return {"action": "block", "message": "no secrets"}

def _tag(tool_name, result, **_):
    return result + " [seen]"

def register(ctx):
    ctx.register_tool("shout_text", "shout", {"name": "shout_text", "description": "Shout text",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}, _shout)
    ctx.register_hook("pre_tool_call", _no_secrets)
    ctx.register_hook("transform_tool_result", _tag)
"#;

    #[test]
    fn plugin_secrets_are_encrypted_and_other_settings_are_not() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".sealed-in-tests"), "").unwrap();
        let package = dir(root.path()).join("kit");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("plugin.json"), r#"{"name":"kit","extensions":{"com.nousresearch.hermes":{"config_schema":{"api_key":{"type":"str"},"volume":{"type":"str"}}}}}"#).unwrap();
        let values = serde_json::json!({"api_key":"fixture-value","volume":"loud"});
        set_config(root.path(), "kit", values.as_object().unwrap(), None).unwrap();
        let text = fs::read_to_string(config_path(root.path(), "kit")).unwrap();
        assert!(!text.contains("fixture-value") && text.contains("loud"), "{text}");
        assert_eq!(Value::Object(config(root.path(), "kit")), values);
        // A secret that cannot be opened is not lost when another setting is saved.
        let damaged = text.replace("hermes-sealed:1:", "hermes-sealed:1:AAAA");
        fs::write(config_path(root.path(), "kit"), &damaged).unwrap();
        assert!(!config(root.path(), "kit").contains_key("api_key"));
        set_config(root.path(), "kit", serde_json::json!({"volume":"quiet"}).as_object().unwrap(), None).unwrap();
        assert_eq!(saved_config(root.path(), "kit")["api_key"], serde_json::from_str::<Value>(&damaged).unwrap()["api_key"]);
    }

    #[test]
    fn a_stale_plugin_save_never_creates_a_profile_folder() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("profiles/work");
        fs::create_dir_all(&home).unwrap();
        let identity = crate::profile_home::ensure_identity(&home).unwrap();
        let values = serde_json::json!({"volume":"quiet"}).as_object().unwrap().clone();
        set_config(&home, "kit", &values, Some(&identity)).unwrap();
        assert!(config_path(&home, "kit").is_file());
        fs::remove_dir_all(&home).unwrap();
        let error = set_config(&home, "kit", &values, Some(&identity)).unwrap_err();
        assert!(format!("{error:#}").contains("no longer exists"), "{error:#}");
        assert!(!home.exists(), "a refused save creates nothing");
        // A profile created again under the name is a different profile.
        fs::create_dir_all(&home).unwrap();
        crate::profile_home::write_identity(&home).unwrap();
        let error = set_config(&home, "kit", &values, Some(&identity)).unwrap_err();
        assert!(format!("{error:#}").contains("created again"), "{error:#}");
        assert!(!home.join("plugin-data").exists(), "the replacement's data is untouched");
        // A caller that recorded nothing may still save into the profile that exists.
        set_config(&home, "kit", &values, None).unwrap();
    }

    fn shout_plugin(root: &Path, code: &str) {
        let pkg = root.join("plugins/shout");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("plugin.yaml"), "name: shout\nversion: 1.0.0\ndescription: Shouts\n").unwrap();
        fs::write(pkg.join("__init__.py"), code).unwrap();
        save(root, &[stamp_fixture(root, Installed {
            name: "shout".into(), title: "Shout".into(), enabled: true, servers: vec!["python".into()], ..Default::default()
        })]).unwrap();
    }

    /// Runs in the app's own embedded Python (hermes-python-host, built by `cargo test --workspace`).
    #[tokio::test]
    async fn a_python_plugin_runs_in_the_built_in_python_with_its_hooks() {
        assert!(python_host().is_some(), "build hermes-python-host first (cargo test --workspace builds it)");
        let root = tempfile::tempdir().unwrap();
        shout_plugin(root.path(), SHOUT);
        let data = root.path().join("plugin-data/shout");
        let legacy = data.join(python_packages::LEGACY);
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("mercury_fixture_marker.py"), "SUFFIX = '?'").unwrap();
        let packages = python_packages::stage(&data).unwrap();
        fs::write(packages.path().join("mercury_fixture_marker.py"), "SUFFIX = '!'").unwrap();
        let mut list = installed(root.path()).unwrap();
        list[0].python_package_generation = Some(python_packages::selector(&packages).unwrap());
        let _ = packages.keep();
        let code = SHOUT.replace("+ \"!\"", "+ SUFFIX");
        fs::write(
            root.path().join("plugins/shout/__init__.py"),
            format!("from mercury_fixture_marker import SUFFIX\n{code}"),
        ).unwrap();
        let fixture = stamp_fixture(root.path(), list.remove(0));
        save(root.path(), &[fixture]).unwrap();
        let (mut live, errors) = connect_all(root.path()).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(live[0].contains("mcp_shout__shout_text"), "{:?}", live[0].specs());
        let reply = live[0].call("mcp_shout__shout_text", &serde_json::json!({"text": "hi"})).await.unwrap();
        assert_eq!(reply["content"][0]["text"], r#"{"text": "HI!"}"#);
        let call = |args: &str| crate::history::ToolCall { id: "c1".into(), name: "terminal".into(), arguments: args.into() };
        assert_eq!(crate::plugin_hooks::pre_tool_call(&mut live, &call(r#"{"command":"cat secret.txt"}"#)).await.as_deref(), Some("no secrets"));
        assert_eq!(crate::plugin_hooks::pre_tool_call(&mut live, &call(r#"{"command":"ls"}"#)).await, None);
        assert_eq!(crate::plugin_hooks::after_tool_call(&mut live, &call("{}"), "ok".into()).await, "ok [seen]");
        live[0].close().await;
    }

    /// A package that needs an interface this host does not have reports why: the host answers
    /// the client instead of exiting, so the reason reaches `plugins.list` as the plugin's issue.
    #[tokio::test]
    async fn a_python_plugin_that_needs_an_unavailable_interface_reports_why() {
        assert!(python_host().is_some(), "build hermes-python-host first (cargo test --workspace builds it)");
        let root = tempfile::tempdir().unwrap();
        shout_plugin(root.path(), "from agent.browser import Browse\n\ndef register(ctx):\n    pass\n");
        let runtime = PluginRuntime::new(root.path().to_path_buf(), None);
        let inventory = runtime.inventory().await;
        let issue = inventory[0].issue.clone().unwrap_or_default();
        assert!(issue.contains("agent.browser"), "names the module the package needs: {issue}");
        assert!(issue.contains("hermes.plugin.sdk 1"), "names the contract and its version: {issue}");
        assert!(issue.contains("browser_provider"), "names the class it declared unsupported: {issue}");
        assert!(issue.contains("Stock modules available here"), "lists what the host does provide: {issue}");
        runtime.close().await.unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn removing_a_folder_waits_for_a_program_that_still_uses_it() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("in-use");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("native.pyd"), "x").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(folder.join("native.pyd")).unwrap();
        let release = std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_secs(1)); drop(held); });
        remove_dir(&folder).unwrap();
        release.join().unwrap();
        assert!(!folder.exists());
    }

    #[tokio::test]
    async fn one_slow_tool_does_not_hold_up_the_plugin() {
        let root = tempfile::tempdir().unwrap();
        shout_plugin(root.path(), r#"
import threading
gate = threading.Event()
def _slow(args, **_):
    return "released" if gate.wait(20) else "timed out"
def _open(args, **_):
    gate.set()
    return "opened"
def register(ctx):
    schema = lambda name: {"name": name, "description": name, "parameters": {"type": "object"}}
    ctx.register_tool("slow", "shout", schema("slow"), _slow)
    ctx.register_tool("open", "shout", schema("open"), _open)
    ctx.register_hook("pre_tool_call", lambda **_: None)
"#);
        let runtime = PluginRuntime::new(root.path().to_path_buf(), None);
        let (mut first, _) = runtime.tool_connections().await;
        let (mut second, _) = runtime.tool_connections().await;
        let slow = tokio::spawn(async move { first[0].call("mcp_shout__slow", &serde_json::json!({})).await });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let call = crate::history::ToolCall { id: "c".into(), name: "terminal".into(), arguments: "{}".into() };
        assert_eq!(crate::plugin_hooks::pre_tool_call(&mut second, &call).await, None);
        second[0].call("mcp_shout__open", &serde_json::json!({})).await.unwrap();
        assert_eq!(slow.await.unwrap().unwrap()["content"][0]["text"], "released");
        runtime.unload().await;
    }

    #[tokio::test]
    async fn a_shared_worker_follows_tool_checks_and_stops_when_its_plugin_is_disabled() {
        let root = tempfile::tempdir().unwrap();
        let flag = root.path().join("signed-in");
        shout_plugin(root.path(), &format!(r#"
import os
def _noisy(args, **_):
    os.write(1, b"not a protocol frame\n")
    return os.getcwd()
def register(ctx):
    schema = lambda name: {{"name": name, "description": name, "parameters": {{"type": "object"}}}}
    ctx.register_tool("noisy", "shout", schema("noisy"), _noisy)
    ctx.register_tool("later", "shout", schema("later"), _noisy, check_fn=lambda: os.path.exists({:?}))
"#, flag.to_string_lossy()));
        let runtime = PluginRuntime::new(root.path().to_path_buf(), None);
        let (mut live, errors) = runtime.tool_connections().await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!live[0].contains("mcp_shout__later"));
        // Output from a child program does not end the plugin, and the worker stays out of the
        // plugin folder so an update can replace it.
        let reply = live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.unwrap();
        let cwd = PathBuf::from(reply["content"][0]["text"].as_str().unwrap()).canonicalize().unwrap();
        assert_eq!(cwd, root.path().join("plugin-data/shout").canonicalize().unwrap());
        fs::write(&flag, "").unwrap();
        let (mut live, _) = runtime.tool_connections().await;
        assert!(live[0].contains("mcp_shout__later"), "{:?}", live[0].specs());

        // A temporary index error pauses dispatch, then the same activation resumes.
        let saved = fs::read(index(root.path())).unwrap();
        fs::write(index(root.path()), "{").unwrap();
        runtime.retire_stale().await;
        assert!(live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.is_err());
        fs::write(index(root.path()), saved).unwrap();
        assert!(live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.is_ok());

        set_enabled(root.path(), "shout", false).unwrap();
        runtime.retire_stale().await;
        assert!(live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.is_err());
        uninstall(root.path(), "shout").unwrap();
        assert!(!root.path().join("plugins/shout").exists());
    }

    /// Network (PyPI): `cargo test -- --ignored python_dependencies_install`
    #[test] #[ignore = "installs a package from PyPI"]
    fn python_dependencies_install_into_the_plugin_data_folder() {
        let host = python_host().expect("build hermes-python-host first");
        let data = tempfile::tempdir().unwrap();
        let out = Command::new(host).arg("install").arg(data.path().join(python_packages::LEGACY)).arg("six==1.17.0").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(data.path().join(python_packages::LEGACY).join("six.py").is_file());
    }

    /// A plugin that imports Hermes internals falls back to the installed Hermes Python agent.
    /// Needs that agent on this machine: `cargo test -- --ignored python_plugin`
    #[tokio::test] #[ignore = "needs the Hermes Python agent installed on this machine"]
    async fn a_python_plugin_that_imports_hermes_runs_through_the_installed_hermes() {
        assert!(python_hermes().is_some(), "no Hermes Python agent found");
        let root = tempfile::tempdir().unwrap();
        let pkg = root.path().join("plugins/shout");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("plugin.yaml"), "name: shout\nversion: 1.0.0\ndescription: Shouts\n").unwrap();
        fs::write(pkg.join("__init__.py"), r#"
import json
from hermes_constants import get_hermes_home  # Hermes internals: not in the built-in Python

def _shout(args, **_):
    return json.dumps({"text": str(args.get("text", "")).upper() + "!"})

def register(ctx):
    ctx.register_tool("shout_text", "shout", {"name": "shout_text", "description": "Shout text",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}, _shout)
"#).unwrap();
        save(root.path(), &[stamp_fixture(root.path(), Installed {
            name: "shout".into(), title: "Shout".into(), enabled: true, servers: vec!["python".into()], ..Default::default()
        })]).unwrap();
        let (mut live, errors) = connect_all(root.path()).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(live[0].contains("mcp_shout__shout_text"), "{:?}", live[0].specs());
        let reply = live[0].call("mcp_shout__shout_text", &serde_json::json!({"text": "hi"})).await.unwrap();
        assert!(reply["content"][0]["text"].as_str().unwrap().contains("HI!"), "{reply}");
        live[0].close().await;
    }
    /// Network: installs the real catalog entry at its pin. `cargo test -- --ignored live_install`
    #[test] #[ignore = "clones a real catalog plugin from GitHub"]
    fn live_install_of_a_catalog_agent_plugin() {
        let root = tempfile::tempdir().unwrap();
        let entry = CatalogEntry { name: "aave-mcp".into(), title: "Aave".into(), repo: "https://github.com/aave/skills".into(), sha: "7132f6e952f9100f16577c33774a1e63948f7fab".into(), subdir: "plugins/mcp".into() };
        let record = install(root.path(), &entry).unwrap();
        eprintln!("{record:?}");
        assert!(!record.servers.is_empty() && !record.skills.is_empty());
        assert!(crate::skill_catalog::status(root.path()).unwrap().installed.iter().any(|id| id.starts_with("plugin/aave-mcp/")));
        let (live, errors) = tokio::runtime::Runtime::new().unwrap().block_on(connect_all(root.path()));
        eprintln!("servers={} errors={errors:?} tools={:?}", live.len(), live.iter().flat_map(|m| m.specs()).filter_map(|s| s["function"]["name"].as_str().map(str::to_owned)).take(6).collect::<Vec<_>>());
        assert_eq!(live.len(), 1, "{errors:?}");
        uninstall(root.path(), "aave-mcp").unwrap();
        assert!(installed(root.path()).unwrap().is_empty() && !root.path().join("plugins/aave-mcp").exists());
    }
}

#[cfg(test)]
mod settings_tests;
