//! Read-only preflight of a whole stock Hermes Agent profile.
//!
//! The preview reports what a profile import would preserve, transform, skip or
//! leave for the operator to sign in to again, and where each item would land.
//! It never opens a Mercury profile: it only reads the source folder. SQLite
//! databases go through the same private snapshot as conversation import, and
//! every other input is checked for changes across the whole preview.
use super::*;

const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const ATTEMPTS: usize = 3;

/// What an import would do with one source item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Copied as it is.
    Preserve,
    /// Converted into its Mercury equivalent; the report says how.
    Transform,
    /// Left behind; the report says why.
    Skip,
    /// Holds a credential the preview never reads. The operator adds it again
    /// or signs in again in the Mercury profile.
    SignIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewKind {
    Conversation,
    Continuation,
    Project,
    Attachment,
    Persona,
    Memory,
    Skill,
    Routine,
    Settings,
    Credential,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewItem {
    pub kind: PreviewKind,
    /// The same on every preview of the same source item: `hermes:<kind>:<key>`,
    /// where the key is the upstream row id or the profile-relative path.
    pub origin: String,
    pub label: String,
    pub disposition: Disposition,
    /// Where the item lands in the Mercury profile, when it lands anywhere.
    pub destination: Option<String>,
    pub reason: String,
    /// For a project: the folders that become Mercury projects.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<PathBuf>,
    /// For a conversation: the project folder it continues in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

/// The plan a profile import consumes. It holds no credential values and no
/// paths beyond the profile-relative ones and the project folders an operator
/// must confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub version: u32,
    pub schema_version: Option<i64>,
    pub items: Vec<PreviewItem>,
    /// Digests of the supported attachment files included in this preview.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attachment_digests: BTreeMap<String, String>,
}

impl ImportPreview {
    pub fn count(&self, disposition: Disposition) -> usize {
        self.items
            .iter()
            .filter(|item| item.disposition == disposition)
            .count()
    }
}

/// Previews importing the stock Hermes profile at `root` without writing to it
/// or to any Mercury profile.
///
/// A profile that keeps changing while it is read is retried, then refused with
/// a request to finish the active turn or close Hermes.
pub fn preview_hermes_profile(root: &Path) -> Result<ImportPreview> {
    let root = fs::canonicalize(root).context("Choose an existing Hermes profile folder")?;
    ensure!(root.is_dir(), "The Hermes profile path must be a folder");
    ensure!(
        root.join("state.db").is_file() || root.join("config.yaml").is_file(),
        "This folder is not a Hermes profile: it has neither state.db nor config.yaml"
    );
    stable_read(|| profile_stamps(&root), || read_preview(&root))
}

/// Runs `read` until the inputs `stamps` describes stay the same across it.
/// A file read while Hermes rewrites it can fail to parse, so only a failure
/// on unchanged inputs is reported.
fn stable_read<S: PartialEq, T>(
    mut stamps: impl FnMut() -> Result<S>,
    mut read: impl FnMut() -> Result<T>,
) -> Result<T> {
    for _ in 0..ATTEMPTS {
        let before = stamps()?;
        let result = read();
        if before == stamps()? {
            return result;
        }
    }
    bail!(
        "The Hermes profile changed during the preview. Finish the active turn or close Hermes and retry"
    )
}

fn read_preview(root: &Path) -> Result<ImportPreview> {
    let projects = read_projects(root)?;
    let mut items = vec![];
    let mut schema_version = None;
    if root.join("state.db").is_file() {
        let history = HermesHistory::open(&root.join("state.db"))?;
        schema_version = history
            .connection
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .ok();
        items.extend(conversation_items(&history, &projects)?);
    }
    items.extend(projects.iter().map(Project::item));
    items.extend(file_items(root)?);
    let mut attachment_digests = BTreeMap::new();
    let mut attachment_bytes = 0;
    for item in items.iter_mut().filter(|item| item.kind == PreviewKind::Attachment) {
        let Some(path) = item.destination.as_deref() else { continue };
        if let Ok(bytes) = attachments::read(root, path)
            && attachment_bytes + bytes.len() <= MAX_TRANSCRIPT_BYTES
        {
            attachment_bytes += bytes.len();
            attachment_digests.insert(path.to_owned(), crate::native_backup::sha256(&bytes));
        } else {
            item.disposition = Disposition::Skip;
            item.destination = None;
            item.reason = "Recover this file manually. The preview could not verify it within the native attachment limits".into();
        }
    }
    items.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.origin.cmp(&b.origin)));
    Ok(ImportPreview {
        version: 1,
        schema_version,
        items,
        attachment_digests,
    })
}

/// Stamps of everything the preview reads, so a change anywhere in the profile
/// during the preview is noticed.
fn profile_stamps(root: &Path) -> Result<BTreeMap<PathBuf, Option<Stamp>>> {
    let mut stamps = BTreeMap::new();
    for name in [
        "state.db",
        "state.db-wal",
        "state.db-journal",
        "projects.db",
        "projects.db-wal",
        "projects.db-journal",
        "config.yaml",
        ".env",
        "auth.json",
        "SOUL.md",
        "cron/jobs.json",
    ] {
        let path = root.join(name);
        stamps.insert(path.clone(), stamp(&path)?);
    }
    for directory in ["memories", "skills", "attachments"] {
        for path in walk(&root.join(directory), 4)? {
            stamps.insert(path.clone(), stamp(&path)?);
        }
    }
    Ok(stamps)
}

fn conversation_items(history: &HermesHistory, projects: &[Project]) -> Result<Vec<PreviewItem>> {
    let sessions = history.sessions()?;
    let by_id: HashMap<&str, &HermesSession> = sessions
        .iter()
        .map(|session| (session.id.as_str(), session))
        .collect();
    let continues = history.compression_continuations()?;
    let mut items = vec![];
    for session in &sessions {
        let origin = format!("hermes:session:{}", session.id);
        if continues.contains(&session.id) {
            let root = conversation_root(&session.id, &by_id, &continues)?;
            let skipped = skip_reason(session).or_else(|| {
                skip_reason(by_id[root])
                    .map(|_| "Continues a conversation the import leaves behind")
            });
            items.push(match skipped {
                Some(reason) => PreviewItem {
                    folders: vec![],
                    workspace: None,
                    kind: PreviewKind::Continuation,
                    origin,
                    label: session_label(session),
                    disposition: Disposition::Skip,
                    destination: None,
                    reason: reason.into(),
                },
                None => PreviewItem {
                    folders: vec![],
                    workspace: None,
                    kind: PreviewKind::Continuation,
                    origin,
                    label: session_label(session),
                    disposition: Disposition::Transform,
                    destination: Some(format!("hermes:session:{root}")),
                    reason:
                        "Continues a compressed conversation; it is joined into that conversation"
                            .into(),
                },
            });
            continue;
        }
        let (disposition, mut reason) = match skip_reason(session) {
            Some(reason) => (Disposition::Skip, reason.to_owned()),
            None => (
                Disposition::Transform,
                "Text and tool history become a native conversation; the original rows are kept beside it"
                    .to_owned(),
            ),
        };
        let workspace = session
            .cwd
            .as_deref()
            .filter(|_| disposition == Disposition::Transform)
            .and_then(|cwd| projects.iter().find_map(|project| project.folder_for(cwd)));
        let destination = (disposition == Disposition::Transform).then(|| match &workspace {
            Some((project, _)) => format!("conversation in project {project}"),
            None => "conversation".to_owned(),
        });
        let workspace = workspace.map(|(_, folder)| folder).or_else(|| {
            let unavailable = session.cwd.as_ref()
                .filter(|folder| disposition == Disposition::Transform && !folder.is_dir());
            if unavailable.is_some() {
                reason.push_str(". Remap the unavailable workspace or continue without a project");
            }
            unavailable.cloned()
        });
        items.push(PreviewItem {
            folders: vec![],
            workspace,
            kind: PreviewKind::Conversation,
            origin,
            label: session_label(session),
            disposition,
            destination,
            reason,
        });
    }
    Ok(items)
}

/// Why a session is not offered as a conversation, when it is not.
fn skip_reason(session: &HermesSession) -> Option<&'static str> {
    if session.source == "tool" {
        Some("A subagent run, not a conversation of its own")
    } else if session.hidden {
        Some("Hidden in Hermes, so it is not offered as a conversation")
    } else {
        None
    }
}

fn session_label(session: &HermesSession) -> String {
    if session.title.trim().is_empty() {
        "Untitled conversation".into()
    } else {
        session.title.clone()
    }
}

fn conversation_root<'a>(
    id: &'a str,
    by_id: &HashMap<&'a str, &'a HermesSession>,
    continues: &HashSet<String>,
) -> Result<&'a str> {
    let mut current = id;
    for _ in 0..1000 {
        if !continues.contains(current) {
            return Ok(current);
        }
        current = by_id
            .get(current)
            .and_then(|session| session.parent_session_id.as_deref())
            .and_then(|parent| by_id.get_key_value(parent).map(|(key, _)| *key))
            .context("A Hermes compression continuation names a missing conversation")?;
    }
    bail!("Invalid or excessively deep Hermes compression lineage")
}

impl HermesHistory {
    /// Sessions that continue a compressed parent rather than start a
    /// conversation: their parent ended with `compression` and they are not an
    /// explicit branch, delegate or reset.
    fn compression_continuations(&self) -> Result<HashSet<String>> {
        if !self.session_columns.contains("parent_session_id")
            || !self.session_columns.contains("end_reason")
        {
            return Ok(HashSet::new());
        }
        let config = if self.session_columns.contains("model_config") {
            "child.model_config"
        } else {
            "NULL"
        };
        let mut statement = self.connection.prepare(&format!(
            "SELECT child.id, child.source, {config} FROM sessions child \
             JOIN sessions parent ON parent.id = child.parent_session_id \
             WHERE parent.end_reason = 'compression'"
        ))?;
        let mut rows = statement.query([])?;
        let mut continuations = HashSet::new();
        while let Some(row) = rows.next()? {
            ensure!(
                continuations.len() < MAX_SESSIONS,
                "This database has too many compression continuations to preview safely"
            );
            let raw = row_map(row, &["id".into(), "source".into(), "model_config".into()])?;
            let session = HermesSession {
                id: text(&raw, "id").unwrap_or_default(),
                title: String::new(),
                model: None,
                source: text(&raw, "source").unwrap_or_default(),
                cwd: None,
                started_at: 0.0,
                last_activity_at: 0.0,
                message_count: 0,
                archived: false,
                hidden: false,
                parent_session_id: None,
                end_reason: None,
                raw,
            };
            if !explicit_fork(&session) {
                continuations.insert(session.id);
            }
        }
        Ok(continuations)
    }
}

struct Project {
    id: String,
    name: String,
    archived: bool,
    folders: Vec<PathBuf>,
}

impl Project {
    fn existing(&self) -> Vec<&PathBuf> {
        self.folders.iter().filter(|path| path.is_dir()).collect()
    }

    /// The project's name and the deepest of its kept folders that holds `cwd`.
    fn folder_for(&self, cwd: &Path) -> Option<(String, PathBuf)> {
        if self.archived {
            return None;
        }
        self.existing()
            .into_iter()
            .filter(|folder| cwd.starts_with(folder))
            .max_by_key(|folder| folder.components().count())
            .map(|folder| (self.name.clone(), folder.clone()))
    }

    fn item(&self) -> PreviewItem {
        let existing = self.existing();
        let (disposition, destination, reason) = if self.archived {
            (Disposition::Skip, None, "Archived in Hermes".to_owned())
        } else if existing.is_empty() {
            (
                Disposition::Skip,
                None,
                "None of its folders exist on this computer".to_owned(),
            )
        } else if existing.len() < self.folders.len() {
            (
                Disposition::Transform,
                Some(folder_list(&existing)),
                format!(
                    "{} of its {} folders are missing on this computer and are left out",
                    self.folders.len() - existing.len(),
                    self.folders.len()
                ),
            )
        } else {
            (
                Disposition::Preserve,
                Some(folder_list(&existing)),
                "Each folder becomes a Mercury project folder".to_owned(),
            )
        };
        PreviewItem {
            folders: if disposition == Disposition::Skip {
                vec![]
            } else {
                existing.into_iter().cloned().collect()
            },
            workspace: None,
            kind: PreviewKind::Project,
            origin: format!("hermes:project:{}", self.id),
            label: self.name.clone(),
            disposition,
            destination,
            reason,
        }
    }
}

fn folder_list(folders: &[&PathBuf]) -> String {
    folders
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_projects(root: &Path) -> Result<Vec<Project>> {
    let database = root.join("projects.db");
    if !database.is_file() {
        return Ok(vec![]);
    }
    let snapshot = stable_snapshot(&database)?;
    let connection = Connection::open_with_flags(
        snapshot.path().join("state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .context("Could not open the read-only Hermes projects snapshot")?;
    connection.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
    let columns = table_columns(&connection, "projects")?;
    for column in ["id", "name"] {
        ensure!(
            columns.contains(column),
            "Unsupported Hermes projects schema: projects.{column} is missing"
        );
    }
    let archived = if columns.contains("archived") {
        "archived"
    } else {
        "0"
    };
    let primary = if columns.contains("primary_path") {
        "primary_path"
    } else {
        "NULL"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT id, name, {archived}, {primary} FROM projects ORDER BY id"
    ))?;
    let mut rows = statement.query([])?;
    let mut projects = vec![];
    while let Some(row) = rows.next()? {
        ensure!(
            projects.len() < MAX_ENTRIES,
            "This profile has more than {MAX_ENTRIES} projects"
        );
        let primary: Option<String> = row.get(3)?;
        projects.push(Project {
            id: row.get(0)?,
            name: row.get(1)?,
            archived: row.get::<_, i64>(2)? != 0,
            folders: primary.into_iter().map(PathBuf::from).collect(),
        });
    }
    let has_folders = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_folders'",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if has_folders {
        let mut statement = connection
            .prepare("SELECT project_id, path FROM project_folders ORDER BY project_id, path")?;
        let mut rows = statement.query([])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            seen += 1;
            ensure!(
                seen <= MAX_ENTRIES,
                "This profile has more than {MAX_ENTRIES} project folders"
            );
            let (id, path): (String, String) = (row.get(0)?, row.get(1)?);
            if let Some(project) = projects.iter_mut().find(|project| project.id == id) {
                let path = PathBuf::from(path);
                if !project.folders.contains(&path) {
                    project.folders.push(path);
                }
            }
        }
    }
    Ok(projects)
}

fn file_items(root: &Path) -> Result<Vec<PreviewItem>> {
    let mut items = vec![];
    let file =
        |kind, relative: &str, disposition, destination: Option<&str>, reason: &str| PreviewItem {
            folders: vec![],
            workspace: None,
            kind,
            origin: format!("hermes:file:{relative}"),
            label: relative.to_owned(),
            disposition,
            destination: destination.map(str::to_owned),
            reason: reason.to_owned(),
        };
    if root.join("SOUL.md").is_file() {
        items.push(file(
            PreviewKind::Persona,
            "SOUL.md",
            Disposition::Preserve,
            Some("SOUL.md"),
            "The persona is copied as it is",
        ));
    }
    if root.join("config.yaml").is_file() {
        items.push(file(
            PreviewKind::Settings,
            "config.yaml",
            Disposition::Transform,
            Some("profile settings"),
            "Supported settings carry over; provider and model choices are confirmed in Mercury",
        ));
    }
    if root.join("auth.json").is_file() {
        items.push(file(
            PreviewKind::Credential,
            "auth.json",
            Disposition::SignIn,
            None,
            "Provider sign-ins are not transferred; sign in again in Mercury",
        ));
    }
    for name in env_keys(&root.join(".env"))? {
        let (disposition, reason) = match labs_platform(&name) {
            Some(platform) => (Disposition::Skip, labs_reason(platform)),
            None => (
                Disposition::SignIn,
                "The preview never reads secret values; add this secret to the Mercury profile"
                    .into(),
            ),
        };
        items.push(PreviewItem {
            folders: vec![],
            workspace: None,
            kind: PreviewKind::Credential,
            origin: format!("hermes:secret:{name}"),
            label: name,
            disposition,
            destination: None,
            reason,
        });
    }
    for (key, platform) in configured_labs_platforms(root) {
        items.push(PreviewItem {
            folders: vec![],
            workspace: None,
            kind: PreviewKind::Settings,
            origin: format!("hermes:platform:{key}"),
            label: format!("platforms.{key}"),
            disposition: Disposition::Skip,
            destination: None,
            reason: labs_reason(platform),
        });
    }
    for (kind, directory, reason) in [
        (PreviewKind::Memory, "memories", "Memory is copied as it is"),
        (
            PreviewKind::Attachment,
            "attachments",
            "The attached file is copied into the profile",
        ),
    ] {
        for path in walk(&root.join(directory), 4)? {
            let relative = relative(root, &path);
            items.push(file(
                kind,
                &relative,
                Disposition::Preserve,
                Some(&relative),
                reason,
            ));
        }
    }
    let disabled = disabled_skills(root);
    for path in walk(&root.join("skills"), 4)? {
        if path.file_name().is_some_and(|name| name == "SKILL.md") {
            let skill = relative(root, path.parent().unwrap_or(root));
            let label = skill.trim_start_matches("skills/").to_owned();
            let off = !disabled.is_empty()
                && skill_names(&path, &label)
                    .iter()
                    .any(|name| disabled.contains(name));
            let (disposition, destination, reason) = if off {
                (
                    Disposition::Skip,
                    None,
                    "It is turned off in Hermes, so it stays behind; turn it on there and import again to bring it",
                )
            } else {
                (
                    Disposition::Preserve,
                    Some(skill.clone()),
                    "The skill folder is copied as it is",
                )
            };
            items.push(PreviewItem {
                folders: vec![],
                workspace: None,
                kind: PreviewKind::Skill,
                origin: format!("hermes:skill:{skill}"),
                label,
                disposition,
                destination,
                reason: reason.into(),
            });
        }
    }
    items.extend(routine_items(&root.join("cron/jobs.json"))?);
    for (name, reason) in [
        ("cache", "Cached downloads are fetched again when needed"),
        ("logs", "Logs stay on the source computer"),
    ] {
        if root.join(name).is_dir() {
            items.push(file(
                PreviewKind::Other,
                name,
                Disposition::Skip,
                None,
                reason,
            ));
        }
    }
    Ok(items)
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Regular files under `directory`, at most `depth` levels down, in a stable
/// order. Symbolic links are not followed.
/// Messaging integrations Hermes moved to its unsupported Labs set, by settings key and the
/// prefix of their `.env` variables. Mercury has no adapter for them.
const LABS_PLATFORMS: [(&str, &str, &str); 4] = [
    ("dingtalk", "DINGTALK_", "DingTalk"),
    ("wecom", "WECOM_", "WeCom"),
    ("wecom_callback", "WECOM_CALLBACK_", "WeCom"),
    ("yuanbao", "YUANBAO_", "Yuanbao"),
];

fn labs_platform(variable: &str) -> Option<&'static str> {
    LABS_PLATFORMS
        .iter()
        .find(|(_, prefix, _)| variable.starts_with(prefix))
        .map(|(_, _, label)| *label)
}

fn labs_reason(platform: &str) -> String {
    format!(
        "{platform} is an upstream Labs integration that Mercury does not support, so this stays behind and nothing connects to it"
    )
}

/// The Labs integrations with their own section under `platforms` in config.yaml.
fn configured_labs_platforms(root: &Path) -> Vec<(&'static str, &'static str)> {
    let Some(config) = fs::read_to_string(root.join("config.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok())
    else {
        return vec![];
    };
    LABS_PLATFORMS
        .iter()
        .filter(|(key, _, _)| !config["platforms"][*key].is_null())
        .map(|(key, _, label)| (*key, *label))
        .collect()
}

/// Skills listed under `skills.disabled` in the profile's config.yaml. Hermes takes a list, one
/// name, or a list written as a string, and never turns off its own `hermes-agent` skill.
fn disabled_skills(root: &Path) -> BTreeSet<String> {
    let Some(config) = fs::read_to_string(root.join("config.yaml"))
        .ok()
        .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(&text).ok())
    else {
        return BTreeSet::new();
    };
    let names = match &config["skills"]["disabled"] {
        serde_yaml::Value::Sequence(names) => names.clone(),
        serde_yaml::Value::String(text) if text.trim_start().starts_with('[') => {
            serde_yaml::from_str(text).unwrap_or_default()
        }
        name @ serde_yaml::Value::String(_) => vec![name.clone()],
        _ => vec![],
    };
    names
        .iter()
        .filter_map(|name| Some(name.as_str()?.trim().to_owned()))
        .filter(|name| !name.is_empty() && name != "hermes-agent")
        .collect()
}

/// The names `skills.disabled` matches a skill by: its declared name, or the folder name when it
/// declares none, and its path inside `skills/`.
fn skill_names(skill_md: &Path, path: &str) -> Vec<String> {
    let declared = fs::read_to_string(skill_md).ok().and_then(|text| {
        let body = text.strip_prefix("---")?;
        let front = &body[..body.find("\n---")?];
        let front: serde_yaml::Value = serde_yaml::from_str(front).ok()?;
        Some(front["name"].as_str()?.trim().to_owned())
    });
    let folder = path.rsplit('/').next().unwrap_or(path).to_owned();
    vec![declared.unwrap_or(folder), path.to_owned()]
}

fn walk(directory: &Path, depth: usize) -> Result<Vec<PathBuf>> {
    let mut files = vec![];
    if fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Ok(files);
    }
    let mut pending = vec![(directory.to_path_buf(), 0)];
    while let Some((current, level)) = pending.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() && level + 1 < depth {
                pending.push((entry.path(), level + 1));
            } else if kind.is_file() {
                files.push(entry.path());
                ensure!(
                    files.len() <= MAX_ENTRIES,
                    "{} holds more than {MAX_ENTRIES} files",
                    directory.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
    }
    files.sort();
    Ok(files)
}

fn read_small(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(state) = stamp(path)? else {
        return Ok(None);
    };
    ensure!(
        state.len <= MAX_TEXT_BYTES,
        "{} is larger than the 8 MiB preview limit",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    Ok(Some(fs::read(path)?))
}

/// The variable names in a `.env` file. Values are dropped as soon as the line
/// is split, so they never reach the preview.
fn env_keys(path: &Path) -> Result<Vec<String>> {
    let Some(bytes) = read_small(path)? else {
        return Ok(vec![]);
    };
    let mut keys: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, _) = line.split_once('=')?;
            let key = key.trim();
            (!key.is_empty()
                && !key.starts_with('#')
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
            .then(|| key.to_owned())
        })
        .collect();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

fn routine_items(path: &Path) -> Result<Vec<PreviewItem>> {
    let Some(bytes) = read_small(path)? else {
        return Ok(vec![]);
    };
    let document: Value = serde_json::from_slice(&bytes)
        .context("cron/jobs.json is not valid JSON; fix or remove it and retry")?;
    let jobs = document
        .get("jobs")
        .unwrap_or(&document)
        .as_array()
        .context("cron/jobs.json does not hold a list of jobs")?;
    ensure!(
        jobs.len() <= MAX_ENTRIES,
        "cron/jobs.json holds more than {MAX_ENTRIES} jobs"
    );
    Ok(jobs
        .iter()
        .enumerate()
        .map(|(index, job)| {
            let id = job
                .get("id")
                .and_then(Value::as_str)
                .map_or_else(|| format!("#{index}"), str::to_owned);
            let name = job
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .map_or_else(|| id.clone(), str::to_owned);
            PreviewItem {
                folders: vec![],
                workspace: None,
                kind: PreviewKind::Routine,
                origin: format!("hermes:routine:{id}"),
                label: name.clone(),
                disposition: Disposition::Transform,
                destination: Some(format!("routine {name} (paused)")),
                reason: "Imported paused so it cannot run twice; resume it after checking where it delivers"
                    .into(),
            }
        })
        .collect())
}

#[cfg(test)]
pub(super) mod tests;
