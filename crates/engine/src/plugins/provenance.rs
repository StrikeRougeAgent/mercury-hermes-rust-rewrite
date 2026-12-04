//! Local, profile-owned plugin provenance and admission policy.
//!
//! `plugins/policy.json` contains `dependency_approvals` and `revocations` arrays.
//! Approvals bind name, source and the exact ordered requirements. Revocations are
//! `{ "kind": "plugin", "name": ... }` or `{ "kind": "source",
//! "repository": ..., "commit": ... }`; an omitted commit revokes the source.
use super::{
    CatalogEntry, Installed, installed, python_packages, read_package, wait_for_installation,
};
use anyhow::{Context, Result, bail, ensure};
use ring::digest::{Context as Digest, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginSource {
    pub repository: String,
    pub commit: String,
    pub subdir: String,
}

fn repository(value: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(value).context("Invalid plugin repository URL")?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Plugin repository must be an HTTPS URL without credentials, query or fragment"
    );
    ensure!(
        !url.path().contains('%') && !url.path().contains('\\'),
        "Invalid plugin repository path"
    );
    let mut path = url.path().trim_end_matches('/').to_owned();
    // GitHub treats owner/repository names case-insensitively and serves both
    // the web URL and its .git form as the same repository.
    if url.host_str() == Some("github.com") {
        let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
        ensure!(
            parts.len() == 2,
            "GitHub repository URL must identify an owner and repository"
        );
        let owner = parts[0].to_ascii_lowercase();
        let repo = parts[1].to_ascii_lowercase();
        let repo = repo.strip_suffix(".git").unwrap_or(&repo);
        ensure!(!repo.is_empty(), "GitHub repository name is required");
        path = format!("/{owner}/{repo}");
    }
    ensure!(
        !path.is_empty() && path != "/",
        "Plugin repository path is required"
    );
    url.set_path(&path);
    Ok(url.to_string())
}
fn commit(value: &str) -> Result<String> {
    ensure!(
        value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()),
        "Plugin commit must be an exact 40-character hexadecimal pin"
    );
    Ok(value.to_ascii_lowercase())
}
fn subdir(value: &str) -> Result<String> {
    if value.is_empty() {
        return Ok(String::new());
    }
    let path = Path::new(value);
    ensure!(
        path.components().all(|c| matches!(c, Component::Normal(_))),
        "Invalid plugin subdirectory"
    );
    let mut parts = Vec::new();
    for part in path.components() {
        let Component::Normal(part) = part else {
            bail!("Invalid plugin subdirectory")
        };
        let s = part.to_str().context("Plugin subdirectory is not UTF-8")?;
        portable(s)?;
        parts.push(s);
    }
    Ok(parts.join("/"))
}
impl PluginSource {
    pub fn from_catalog(entry: &CatalogEntry) -> Result<Self> {
        Ok(Self {
            repository: repository(&entry.repo)?,
            commit: commit(&entry.sha)?,
            subdir: subdir(&entry.subdir)?,
        })
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            repository(&self.repository)? == self.repository
                && commit(&self.commit)? == self.commit
                && subdir(&self.subdir)? == self.subdir,
            "Plugin source is not normalized"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginProvenance {
    pub version: u32,
    pub source: PluginSource,
    pub checkout_sha256: String,
    pub python_requirements: Vec<String>,
    pub python_packages_sha256: Option<String>,
}
impl PluginProvenance {
    pub fn capture(
        source: PluginSource,
        checkout: &Path,
        requirements: &[String],
        packages: Option<&Path>,
    ) -> Result<Self> {
        source.validate()?;
        Ok(Self {
            version: 1,
            source,
            checkout_sha256: tree_hash(checkout)?,
            python_requirements: requirements.to_vec(),
            python_packages_sha256: packages.map(tree_hash).transpose()?,
        })
    }
}

// Restrict names to a portable subset, avoiding platform aliasing and ambiguous framing.
fn portable(s: &str) -> Result<()> {
    ensure!(
        !s.is_empty()
            && s != "."
            && s != ".."
            && !s.ends_with('.')
            && !s.ends_with(' ')
            && !s.chars().any(|c| c.is_control()
                || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')),
        "Plugin tree contains a nonportable path"
    );
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    ensure!(
        !matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ),
        "Plugin tree contains a reserved path"
    );
    Ok(())
}
fn metadata(path: &Path) -> Result<fs::Metadata> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("Cannot inspect {}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Plugin tree contains a reparse point"
        );
    }
    ensure!(
        !meta.file_type().is_symlink() && (meta.is_dir() || meta.is_file()),
        "Plugin tree contains a link or special file"
    );
    Ok(meta)
}
fn frame(hash: &mut Digest, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}
fn hash_dir(hash: &mut Digest, root: &Path, relative: &str) -> Result<()> {
    let path = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    ensure!(
        metadata(&path)?.is_dir(),
        "Plugin tree directory is unavailable"
    );
    let mut entries = Vec::new();
    for entry in fs::read_dir(&path)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Plugin tree path is not UTF-8"))?;
        portable(&name)?;
        entries.push((name, entry));
    }
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut names = std::collections::BTreeSet::new();
    for (name, entry) in entries {
        ensure!(
            names.insert(name.to_lowercase()),
            "Plugin tree has case-colliding paths"
        );
        let rel = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let meta = metadata(&entry.path())?;
        frame(hash, rel.as_bytes());
        if meta.is_dir() {
            frame(hash, b"directory");
            hash_dir(hash, root, &rel)?;
        } else {
            frame(hash, b"file");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                hash.update(&(meta.permissions().mode() & 0o111).to_be_bytes());
            }
            hash.update(&meta.len().to_be_bytes());
            let mut file = fs::File::open(entry.path())?;
            let mut buf = [0u8; 65536];
            let mut total = 0u64;
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                hash.update(&buf[..n]);
            }
            ensure!(total == meta.len(), "Plugin file changed while hashing");
        }
    }
    Ok(())
}
fn tree_hash(root: &Path) -> Result<String> {
    let mut hash = Digest::new(&SHA256);
    frame(&mut hash, b"mercury-plugin-tree-v1");
    hash_dir(&mut hash, root, "")?;
    Ok(hash
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DependencyApproval {
    pub name: String,
    pub source: PluginSource,
    pub requirements: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Revocation {
    Plugin {
        name: String,
    },
    Source {
        repository: String,
        #[serde(default)]
        commit: Option<String>,
    },
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PluginPolicy {
    #[serde(default)]
    pub dependency_approvals: Vec<DependencyApproval>,
    #[serde(default)]
    pub revocations: Vec<Revocation>,
}
impl PluginPolicy {
    pub fn read(root: &Path) -> Result<Self> {
        let bytes = match fs::read(root.join("plugins/policy.json")) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e).context("Cannot read plugin policy"),
        };
        let policy: Self = serde_json::from_slice(&bytes).context("Invalid plugin policy")?;
        policy.normalized()
    }
    fn normalized(&self) -> Result<Self> {
        let mut policy = self.clone();
        for approval in &mut policy.dependency_approvals {
            ensure!(
                super::valid_name(&approval.name),
                "Invalid plugin name in dependency approval"
            );
            approval.source.repository = repository(&approval.source.repository)?;
            approval.source.commit = commit(&approval.source.commit)?;
            approval.source.subdir = subdir(&approval.source.subdir)?;
        }
        for revocation in &mut policy.revocations {
            match revocation {
                Revocation::Plugin { name } => {
                    ensure!(super::valid_name(name), "Invalid revoked plugin name")
                }
                Revocation::Source {
                    repository: repo,
                    commit: pin,
                } => {
                    *repo = repository(repo)?;
                    if let Some(pin) = pin {
                        *pin = commit(pin)?;
                    }
                }
            }
        }
        Ok(policy)
    }
    fn name_revoked(&self, name: &str) -> bool {
        self.revocations
            .iter()
            .any(|r| matches!(r, Revocation::Plugin { name: n } if n == name))
    }
    fn source_revoked(&self, name: &str, source: &PluginSource) -> bool {
        self.name_revoked(name)
            || self.revocations.iter().any(|r| {
                matches!(r,
            Revocation::Source { repository, commit } if repository == &source.repository
                && commit.as_ref().is_none_or(|c| c == &source.commit))
            })
    }
    pub fn check_source(&self, name: &str, source: &PluginSource) -> Result<()> {
        let policy = self.normalized()?;
        source.validate()?;
        ensure!(
            !policy.source_revoked(name, source),
            "Plugin or its source has been revoked by local policy"
        );
        Ok(())
    }
    pub fn check_candidate(
        &self,
        name: &str,
        source: &PluginSource,
        requirements: &[String],
    ) -> Result<()> {
        let policy = self.normalized()?;
        policy.check_source(name, source)?;
        ensure!(
            requirements.is_empty()
                || policy.dependency_approvals.iter().any(|a| a.name == name
                    && a.source == *source
                    && a.requirements == requirements),
            "Plugin dependencies require approval for this exact source and requirements"
        );
        Ok(())
    }
}
pub fn write_policy(root: &Path, policy: &PluginPolicy) -> Result<()> {
    let policy = policy.normalized()?;
    let _lock = wait_for_installation(root)?;
    fs::create_dir_all(root.join("plugins"))?;
    let mut file = tempfile::NamedTempFile::new_in(root.join("plugins"))?;
    serde_json::to_writer_pretty(&mut file, &policy)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist(root.join("plugins/policy.json"))?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceState {
    Trusted,
    NeedsReview,
    Revoked,
    Drift,
    DependenciesUnapproved,
    PolicyError,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProvenanceStatus {
    pub state: ProvenanceState,
    pub reason: Option<String>,
}
fn status(state: ProvenanceState, reason: impl Into<String>) -> ProvenanceStatus {
    ProvenanceStatus {
        state,
        reason: Some(reason.into()),
    }
}
pub fn provenance_status(root: &Path, plugin: &Installed) -> ProvenanceStatus {
    let policy = match PluginPolicy::read(root) {
        Ok(p) => p,
        Err(e) => return status(ProvenanceState::PolicyError, format!("{e:#}")),
    };
    if policy.name_revoked(&plugin.name) {
        return status(ProvenanceState::Revoked, "Plugin revoked by local policy");
    }
    let Some(p) = &plugin.provenance else {
        return status(
            ProvenanceState::NeedsReview,
            "Plugin has no recorded provenance; review and reinstall it",
        );
    };
    if let Err(e) = p.source.validate() {
        return status(ProvenanceState::Drift, format!("{e:#}"));
    }
    if policy.source_revoked(&plugin.name, &p.source) {
        return status(
            ProvenanceState::Revoked,
            "Plugin source revoked by local policy",
        );
    }
    if p.version != 1 || p.source.commit != plugin.sha {
        return status(
            ProvenanceState::Drift,
            "Plugin identity does not match its provenance",
        );
    }
    if let Err(e) = policy.check_candidate(&plugin.name, &p.source, &p.python_requirements) {
        return status(ProvenanceState::DependenciesUnapproved, format!("{e:#}"));
    }
    let checked = (|| -> Result<()> {
        ensure!(super::valid_name(&plugin.name), "Invalid plugin name");
        let checkout = root.join("plugins").join(&plugin.name);
        let package = read_package(&checkout)?;
        ensure!(
            package.python_dependencies == p.python_requirements,
            "Plugin dependency declarations changed"
        );
        let python = package.servers.contains_key("python");
        ensure!(
            python == p.python_packages_sha256.is_some(),
            "Plugin package generation evidence is missing"
        );
        let packages = if python {
            let generation = plugin
                .python_package_generation
                .as_deref()
                .context("Plugin package generation is missing")?;
            Some(python_packages::selected(
                &root.join("plugin-data").join(&plugin.name),
                Some(generation),
            )?)
        } else {
            None
        };
        let actual = PluginProvenance::capture(
            p.source.clone(),
            &checkout,
            &package.python_dependencies,
            packages.as_deref(),
        )?;
        ensure!(
            actual.checkout_sha256 == p.checkout_sha256,
            "Plugin checkout files changed; review the edits and reinstall"
        );
        ensure!(
            actual.python_packages_sha256 == p.python_packages_sha256,
            "Plugin dependency package files changed; reinstall the reviewed pin"
        );
        Ok(())
    })();
    match checked {
        Ok(()) => ProvenanceStatus {
            state: ProvenanceState::Trusted,
            reason: None,
        },
        Err(e) => status(ProvenanceState::Drift, format!("{e:#}")),
    }
}
pub(crate) fn require_admitted(root: &Path, plugin: &Installed) -> Result<()> {
    let result = provenance_status(root, plugin);
    ensure!(
        result.state == ProvenanceState::Trusted,
        "{}",
        result
            .reason
            .unwrap_or_else(|| "Plugin needs review".into())
    );
    Ok(())
}
#[derive(Clone, Debug)]
pub(crate) struct PluginAdmission {
    root: PathBuf,
    plugin: Installed,
}
impl PluginAdmission {
    pub(crate) fn new(root: &Path, plugin: &Installed) -> Self {
        Self {
            root: root.to_path_buf(),
            plugin: plugin.clone(),
        }
    }
    fn current(&self, enabled: bool, revision: bool) -> Result<Installed> {
        let p = installed(&self.root)?
            .into_iter()
            .find(|p| p.name == self.plugin.name)
            .context("Plugin is no longer installed")?;
        ensure!(
            (!enabled || p.enabled)
                && p.sha == self.plugin.sha
                && (!revision || p.revision == self.plugin.revision)
                && p.python_package_generation == self.plugin.python_package_generation
                && p.provenance == self.plugin.provenance,
            "Plugin installation changed"
        );
        let provenance = p
            .provenance
            .as_ref()
            .context("Plugin provenance needs review")?;
        ensure!(
            provenance.version == 1 && provenance.source.commit == p.sha,
            "Plugin provenance changed"
        );
        PluginPolicy::read(&self.root)?.check_candidate(
            &p.name,
            &provenance.source,
            &provenance.python_requirements,
        )?;
        Ok(p)
    }
    pub(crate) fn check(&self) -> Result<()> {
        self.current(true, true).map(|_| ())
    }
    pub(super) fn check_configured(&self) -> Result<()> {
        self.current(false, true).map(|_| ())
    }
    pub(crate) fn verify(&self) -> Result<()> {
        let p = self.current(true, true)?;
        require_admitted(&self.root, &p)
    }
    pub(crate) async fn verify_for_dispatch(&self) -> Result<()> {
        self.check()?;
        let admission = self.clone();
        tokio::task::spawn_blocking(move || admission.verify())
            .await
            .context("Could not verify plugin artifacts")??;
        self.check()
    }
    pub(crate) fn can_unload(&self) -> bool {
        self.current(false, false)
            .and_then(|p| require_admitted(&self.root, &p))
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn github_alias_revocation_matches_only_the_pinned_commit() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("plugins")).unwrap();
        let pin = "abcdef0123456789abcdef0123456789abcdef01";
        let raw = format!(
            r#"{{"revocations":[{{"kind":"source","repository":"https://GitHub.com/Example/Plugin.GIT/","commit":"{}"}}]}}"#,
            pin.to_ascii_uppercase()
        );
        fs::write(dir.path().join("plugins/policy.json"), raw).unwrap();
        let policy = PluginPolicy::read(dir.path()).unwrap();
        let entry = CatalogEntry {
            name: "example".into(),
            repo: "https://github.com/example/plugin".into(),
            sha: pin.into(),
            ..Default::default()
        };
        let source = PluginSource::from_catalog(&entry).unwrap();
        assert!(policy.check_source("example", &source).is_err());
        let newer = PluginSource {
            commit: "123456789abcdef0123456789abcdef012345678".into(),
            ..source
        };
        assert!(policy.check_source("example", &newer).is_ok());
    }
}
