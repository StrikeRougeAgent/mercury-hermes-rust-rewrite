//! Profile-owned, reviewed text skills.
//!
//! This store deliberately lives in `mercury.db`'s generic document records rather than in a
//! directory. That keeps accepted content and outstanding reviews together with a profile export,
//! and means an agent never receives ambient filesystem authority over a skill library.

use crate::db::{self, Document};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_yaml::Value as Yaml;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

mod consolidation;
mod index;
pub use index::description_limit;
pub(crate) use index::clip as clip_description;

mod curation;
mod provenance;
mod rollback;

pub use curation::{CuratorPolicy, CuratorStatus};
pub use provenance::{ProposalOrigin, ProposalSource, SkillSource, SkillUse};

const DOCUMENT: &str = "managed-skills";
const VERSION: &str = r#"{"format":1}"#;
const MAX_NAME: usize = 64;
const MAX_PATH: usize = 512;
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_SKILL_BYTES: usize = 512 * 1024;
const MAX_FILES: usize = 64;
const MAX_SKILLS: usize = 256;
const MAX_OPERATIONS: usize = 32;
const MAX_DESCRIPTION: usize = 1024;
const MAX_REVIEWS: usize = 256;
const MAX_SETTLED_REVIEWS: usize = 32;
const MAX_DOCUMENT_BYTES: usize = 900 * 1024;
static NEXT_REVIEW: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct Store {
    root: std::path::PathBuf,
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Self { root: root.into() }
    }

    pub fn list(&self, include_archived: bool) -> Result<Vec<SkillSummary>> {
        self.read_library(|library, db| {
            let states = curation::load_states(db, None)?;
            Ok(library
                .skills
                .iter()
                .filter(|(_, skill)| include_archived || !skill.archived)
                .map(|(name, skill)| summary(name, skill, states.get(name)))
                .collect())
        })
    }

    pub fn read(
        &self,
        name: &str,
        file_path: Option<&str>,
        include_archived: bool,
    ) -> Result<SkillFile> {
        validate_name(name)?;
        let path = file_path.unwrap_or("SKILL.md");
        validate_path(path)?;
        self.read_library(|library, db| {
            let skill = library.skill(name, include_archived)?;
            let content = skill
                .files
                .get(path)
                .context("Managed skill file not found")?
                .clone();
            let state = curation::load_states(db, Some(name))?;
            Ok(SkillFile {
                skill: summary(name, skill, state.get(name)),
                path: path.into(),
                content,
            })
        })
    }

    /// Read all files of one active skill from the same revision.
    pub fn read_snapshot(&self, name: &str) -> Result<SkillSnapshot> {
        validate_name(name)?;
        self.read_library(|library, db| {
            let skill = library.skill(name, false)?;
            let state = curation::load_states(db, Some(name))?;
            Ok(SkillSnapshot {
                skill: summary(name, skill, state.get(name)),
                files: skill.files.clone(),
            })
        })
    }

    fn read_library<T>(
        &self,
        read: impl FnOnce(&Library, Option<&Connection>) -> Result<T>,
    ) -> Result<T> {
        let Some(mut db) = db::open_existing(&self.root)? else {
            return read(&Library::default(), None);
        };
        let transaction = db.transaction()?;
        let document = db::read_document_in(&transaction, DOCUMENT)?;
        read(
            &Library::from_document(document.as_ref())?,
            Some(&transaction),
        )
    }

    /// Validate a complete batch against its exact current target revisions, then retain an
    /// immutable review. Invalid batches leave no review behind.
    pub fn propose(&self, operations: Vec<Operation>) -> Result<ReviewSummary> {
        validate_operations(&operations)?;
        self.propose_review(None, operations, None, None)
    }

    pub fn propose_from(
        &self,
        operations: Vec<Operation>,
        source: ProposalSource,
    ) -> Result<ReviewSummary> {
        validate_operations(&operations)?;
        self.propose_review(None, operations, Some(source), None)
    }

    /// Find a retained review by its command key and input fingerprint.
    pub fn command_review(&self, key: &str, fingerprint: &str) -> Result<Option<ReviewSummary>> {
        validate_command_hashes(key, fingerprint)?;
        load(&self.root)?.command_review(key, fingerprint)
    }

    /// Stage the command and its review together, or return the original review on replay.
    pub fn propose_command(
        &self,
        key: &str,
        fingerprint: &str,
        operations: Vec<Operation>,
    ) -> Result<ReviewSummary> {
        self.propose_command_review(key, fingerprint, operations, None)
    }

    pub fn propose_command_from(
        &self,
        key: &str,
        fingerprint: &str,
        operations: Vec<Operation>,
        source: ProposalSource,
    ) -> Result<ReviewSummary> {
        self.propose_command_review(key, fingerprint, operations, Some(source))
    }

    fn propose_command_review(
        &self,
        key: &str,
        fingerprint: &str,
        operations: Vec<Operation>,
        source: Option<ProposalSource>,
    ) -> Result<ReviewSummary> {
        validate_command_hashes(key, fingerprint)?;
        self.propose_review(
            Some(CommandRequest {
                key: key.into(),
                fingerprint: fingerprint.into(),
            }),
            operations,
            source,
            None,
        )
    }

    fn propose_review(
        &self,
        command: Option<CommandRequest>,
        mut operations: Vec<Operation>,
        source: Option<ProposalSource>,
        consolidation: Option<consolidation::Scope>,
    ) -> Result<ReviewSummary> {
        let id = review_id();
        db::edit_document(&self.root, DOCUMENT, |change, document| {
            let mut library = Library::from_document(document)?;
            if let Some(command) = &command {
                if let Some(review) = library.command_review(&command.key, &command.fingerprint)? {
                    return Ok((document.expect("review was loaded").clone(), review));
                }
                validate_operations(&operations)?;
            }
            if let Some(scope) = &consolidation {
                scope.bind_operations(&mut operations)?;
                scope.check_current(&library, change, None)?;
            }
            ensure!(
                !library.reviews.contains_key(&id),
                "Managed skill review ID collision"
            );
            let before = library.skills.clone();
            let mut proposed = before.clone();
            apply(&mut proposed, &operations)?;
            let limit = description_limit(&self.root);
            for operation in &operations {
                if let Some(skill) = proposed.get(&operation.name)
                    && before.get(&operation.name).is_none_or(|old| old.description != skill.description)
                {
                    ensure!(skill.description.chars().count() <= limit,
                        "Skill descriptions must fit the configured index limit of {limit} characters");
                }
            }
            ensure!(proposed.len() <= MAX_SKILLS, "Too many managed skills");
            let changes = changes(&before, &proposed, &operations)?;
            let review = Review {
                id: id.clone(),
                revision: format!("{id}:1"),
                status: ReviewStatus::Pending,
                skills: operations
                    .iter()
                    .map(|operation| operation.name.clone())
                    .collect(),
                changes,
            };
            library.reviews.insert(
                id.clone(),
                StoredReview {
                    review: review.clone(),
                    operations,
                    command,
                    consolidation,
                },
            );
            // A review contains its exact diff as well as the immutable operations. Check the
            // larger approved shape now, so staging cannot create a pending review that could
            // never be accepted under the persisted-store bounds.
            let mut approved = library.clone();
            approved.skills = proposed;
            approved.into_document()?;
            provenance::record_proposal(change, &id, source.as_ref())?;
            let result = review.summary();
            Ok((library.into_document()?, result))
        })
    }

    pub fn reviews(&self) -> Result<Vec<ReviewSummary>> {
        let library = load(&self.root)?;
        Ok(library
            .reviews
            .values()
            .filter(|review| review.review.status == ReviewStatus::Pending)
            .map(|review| review.review.summary())
            .collect())
    }

    pub fn review(&self, id: &str) -> Result<Review> {
        validate_review_id(id)?;
        load(&self.root)?
            .reviews
            .get(id)
            .map(|review| review.review.clone())
            .context("Managed skill review not found")
    }

    /// Settle the exact review revision. Approval replays the immutable proposal only after
    /// checking every target in the same write transaction, so a changed/protected target cannot
    /// partially apply a multi-skill batch.
    pub fn resolve(
        &self,
        id: &str,
        expected_revision: &str,
        approve: bool,
    ) -> Result<ReviewSummary> {
        validate_review_id(id)?;
        ensure!(
            !expected_revision.is_empty() && expected_revision.len() <= 160,
            "Invalid managed skill review revision"
        );
        db::edit_document(&self.root, DOCUMENT, |change, document| {
            let mut library = Library::from_document(document)?;
            let stored = library
                .reviews
                .get(id)
                .cloned()
                .context("Managed skill review not found")?;
            ensure!(
                stored.review.status == ReviewStatus::Pending,
                "Managed skill review is already settled"
            );
            if stored.review.revision != expected_revision {
                return Err(SkillConflict::StaleRevision.into());
            }
            let source = provenance::resolve_proposal(change, id)?;
            if approve {
                if let Some(scope) = &stored.consolidation {
                    scope.check_current(&library, change, Some(id))?;
                }
                let before = library.skills.clone();
                apply(&mut library.skills, &stored.operations)?;
                ensure!(
                    library.skills.len() <= MAX_SKILLS,
                    "Too many managed skills"
                );
                ensure!(
                    changes(&before, &library.skills, &stored.operations)? == stored.review.changes,
                    "Managed skill review changed; inspect it again"
                );
                let now_ms = chrono::Utc::now().timestamp_millis();
                for operation in &stored.operations {
                    let name = &operation.name;
                    let prior = before.get(name);
                    let skill = &library.skills[name];
                    provenance::record_revision(
                        change,
                        name,
                        prior.map(|skill| skill.revision),
                        skill.revision,
                        provenance::RevisionEvent::approved(operation.action, &source, id, now_ms),
                    )?;
                    let files_changed = prior.is_none_or(|old| old.files != skill.files);
                    if files_changed {
                        if let Some(old) = prior {
                            rollback::keep_files(change, name, old.revision, &old.files)?;
                        }
                        rollback::keep_files(change, name, skill.revision, &skill.files)?;
                    }
                    if files_changed || matches!(operation.action, SkillAction::Restore) {
                        curation::touch(change, name, &source.origin, prior.is_none(), now_ms)?;
                    }
                }
            }
            let review = library.reviews.get_mut(id).expect("review was loaded");
            review.review.status = if approve {
                ReviewStatus::Approved
            } else {
                ReviewStatus::Rejected
            };
            let result = review.review.summary();
            Ok((library.into_document()?, result))
        })
    }

    pub fn set_protected(
        &self,
        name: &str,
        expected_revision: u64,
        protected: bool,
    ) -> Result<SkillSummary> {
        validate_name(name)?;
        db::edit_document(&self.root, DOCUMENT, |change, document| {
            let mut library = Library::from_document(document)?;
            let skill = library
                .skills
                .get_mut(name)
                .context("Managed skill not found")?;
            if skill.revision != expected_revision {
                return Err(SkillConflict::StaleRevision.into());
            }
            if skill.protected != protected {
                skill.protected = protected;
                skill.revision = next_revision(skill.revision)?;
                provenance::record_revision(
                    change,
                    name,
                    Some(expected_revision),
                    skill.revision,
                    provenance::RevisionEvent::operator(
                        if protected { "protect" } else { "unprotect" },
                        chrono::Utc::now().timestamp_millis(),
                    ),
                )?;
            }
            let state = curation::load_states(Some(change), Some(name))?;
            let result = summary(name, skill, state.get(name));
            Ok((library.into_document()?, result))
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub revision: u64,
    pub archived: bool,
    pub protected: bool,
    pub pinned: bool,
    pub stale: bool,
    pub files: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SkillFile {
    pub skill: SkillSummary,
    pub path: String,
    pub content: String,
}

#[derive(Clone, Debug)]
pub struct SkillSnapshot {
    pub skill: SkillSummary,
    pub files: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillAction {
    Create,
    Edit,
    Archive,
    Restore,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub name: String,
    pub action: SkillAction,
    #[serde(default)]
    pub expected_revision: Option<u64>,
    #[serde(default)]
    pub files: Vec<FileEdit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum FileEdit {
    Put { path: String, content: String },
    Remove { path: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStatus {
    Pending,
    Approved,
    Rejected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewSummary {
    pub id: String,
    pub revision: String,
    pub status: ReviewStatus,
    pub skills: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Review {
    pub id: String,
    pub revision: String,
    pub status: ReviewStatus,
    pub skills: Vec<String>,
    pub changes: Vec<ReviewChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewChange {
    pub name: String,
    pub base_revision: Option<u64>,
    pub before_archived: Option<bool>,
    pub archived: bool,
    pub changed_files: Vec<ReviewFileChange>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFileChange {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillConflict {
    StaleRevision,
    Protected,
}

impl fmt::Display for SkillConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::StaleRevision => {
                "Managed skill changed; inspect the current revision before retrying"
            }
            Self::Protected => "Managed skill is protected",
        })
    }
}
impl std::error::Error for SkillConflict {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillRequestConflict;

impl fmt::Display for SkillRequestConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Managed skill request key was already used for different input")
    }
}
impl std::error::Error for SkillRequestConflict {}

#[derive(Clone, Serialize, Deserialize)]
struct Skill {
    description: String,
    revision: u64,
    archived: bool,
    protected: bool,
    files: BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredReview {
    review: Review,
    operations: Vec<Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<CommandRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    consolidation: Option<consolidation::Scope>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CommandRequest {
    key: String,
    fingerprint: String,
}

fn validate_command_hashes(key: &str, fingerprint: &str) -> Result<()> {
    ensure!(
        [key, fingerprint]
            .iter()
            .all(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())),
        "Invalid managed skill request hash"
    );
    Ok(())
}

#[derive(Clone, Default)]
struct Library {
    skills: BTreeMap<String, Skill>,
    reviews: BTreeMap<String, StoredReview>,
}

impl Library {
    fn skill(&self, name: &str, include_archived: bool) -> Result<&Skill> {
        let skill = self.skills.get(name).context("Managed skill not found")?;
        ensure!(
            include_archived || !skill.archived,
            "Managed skill is archived"
        );
        Ok(skill)
    }

    fn command_review(&self, key: &str, fingerprint: &str) -> Result<Option<ReviewSummary>> {
        for stored in self.reviews.values() {
            if let Some(command) = &stored.command
                && command.key == key
            {
                ensure!(command.fingerprint == fingerprint, SkillRequestConflict);
                return Ok(Some(stored.review.summary()));
            }
        }
        Ok(None)
    }

    fn from_document(document: Option<&Document>) -> Result<Self> {
        let Some(document) = document else {
            return Ok(Self::default());
        };
        ensure!(
            document.body == VERSION,
            "Unsupported managed skill store format"
        );
        let mut out = Self::default();
        for (kind, id, body) in &document.records {
            match kind.as_str() {
                "skill" => {
                    validate_name(id)?;
                    let skill: Skill =
                        serde_json::from_str(body).context("Invalid managed skill record")?;
                    validate_skill(id, &skill)?;
                    ensure!(
                        out.skills.insert(id.clone(), skill).is_none(),
                        "Duplicate managed skill record"
                    );
                }
                "review" => {
                    validate_review_id(id)?;
                    let review: StoredReview =
                        serde_json::from_str(body).context("Invalid managed skill review")?;
                    ensure!(&review.review.id == id, "Managed skill review ID mismatch");
                    ensure!(
                        out.reviews.insert(id.clone(), review).is_none(),
                        "Duplicate managed skill review"
                    );
                }
                _ => bail!("Invalid managed skill record kind"),
            }
        }
        Ok(out)
    }

    fn into_document(mut self) -> Result<Document> {
        self.trim_settled();
        ensure!(
            self.reviews.len() <= MAX_REVIEWS,
            "Too many pending managed skill reviews"
        );
        loop {
            let document = self.document()?;
            if document_bytes(&document)? <= MAX_DOCUMENT_BYTES {
                return Ok(document);
            }
            ensure!(
                self.drop_oldest_settled(),
                "Managed skill store is too large"
            );
        }
    }

    fn document(&self) -> Result<Document> {
        let mut records = Vec::with_capacity(self.skills.len() + self.reviews.len());
        for (name, skill) in &self.skills {
            records.push(("skill".into(), name.clone(), serde_json::to_string(skill)?));
        }
        for (id, review) in &self.reviews {
            records.push(("review".into(), id.clone(), serde_json::to_string(review)?));
        }
        Ok(Document {
            body: VERSION.into(),
            records,
        })
    }

    fn trim_settled(&mut self) {
        while self
            .reviews
            .values()
            .filter(|review| review.review.status != ReviewStatus::Pending)
            .count()
            > MAX_SETTLED_REVIEWS
        {
            if !self.drop_oldest_settled() {
                break;
            }
        }
    }

    fn drop_oldest_settled(&mut self) -> bool {
        let oldest = self
            .reviews
            .iter()
            .find(|(_, review)| review.review.status != ReviewStatus::Pending)
            .map(|(id, _)| id.clone());
        oldest.is_some_and(|id| self.reviews.remove(&id).is_some())
    }
}

fn pending_skills<'a>(
    reviews: &'a BTreeMap<String, StoredReview>,
    except_review: Option<&str>,
) -> BTreeSet<&'a str> {
    reviews
        .iter()
        .filter(|(id, stored)| {
            Some(id.as_str()) != except_review && stored.review.status == ReviewStatus::Pending
        })
        .flat_map(|(_, stored)| {
            stored.review.skills.iter().map(String::as_str).chain(
                stored
                    .consolidation
                    .iter()
                    .flat_map(|scope| scope.revisions.iter().map(|(name, _)| name.as_str())),
            )
        })
        .collect()
}

fn document_bytes(document: &Document) -> Result<usize> {
    document
        .records
        .iter()
        .try_fold(document.body.len(), |total, (kind, id, body)| {
            total.checked_add(kind.len() + id.len() + body.len())
        })
        .context("Managed skill store is too large")
}

impl Review {
    fn summary(&self) -> ReviewSummary {
        ReviewSummary {
            id: self.id.clone(),
            revision: self.revision.clone(),
            status: self.status.clone(),
            skills: self.skills.clone(),
        }
    }
}

fn load(root: &Path) -> Result<Library> {
    let Some(mut db) = db::open_existing(root)? else {
        return Ok(Library::default());
    };
    Library::from_document(db::read_document(&mut db, DOCUMENT)?.as_ref())
}

fn summary(name: &str, skill: &Skill, state: Option<&curation::State>) -> SkillSummary {
    SkillSummary {
        name: name.to_owned(),
        description: skill.description.clone(),
        revision: skill.revision,
        archived: skill.archived,
        protected: skill.protected,
        pinned: state.is_some_and(|state| state.pinned),
        stale: !skill.archived && state.is_some_and(curation::State::is_stale),
        files: skill.files.keys().cloned().collect(),
    }
}

fn apply(skills: &mut BTreeMap<String, Skill>, operations: &[Operation]) -> Result<()> {
    validate_operations(operations)?;
    for operation in operations {
        match operation.action {
            SkillAction::Create => {
                ensure!(
                    operation.expected_revision.is_none(),
                    "New managed skills do not have a revision"
                );
                if skills.contains_key(&operation.name) {
                    return Err(SkillConflict::StaleRevision.into());
                }
                let mut files = BTreeMap::new();
                for edit in &operation.files {
                    let FileEdit::Put { path, content } = edit else {
                        bail!("New managed skills may only add files")
                    };
                    put(&mut files, path, content)?;
                }
                let description = frontmatter(
                    &operation.name,
                    files
                        .get("SKILL.md")
                        .context("Managed skill requires SKILL.md")?,
                )?;
                let skill = Skill {
                    description,
                    revision: 1,
                    archived: false,
                    protected: false,
                    files,
                };
                validate_skill(&operation.name, &skill)?;
                skills.insert(operation.name.clone(), skill);
            }
            SkillAction::Edit => {
                let skill = checked_mut(skills, operation)?;
                ensure!(
                    !skill.archived,
                    "Restore an archived managed skill before editing it"
                );
                ensure!(
                    !operation.files.is_empty(),
                    "An edit needs at least one file change"
                );
                for edit in &operation.files {
                    edit_file(&mut skill.files, edit)?;
                }
                skill.revision = next_revision(skill.revision)?;
                skill.description = frontmatter(
                    &operation.name,
                    skill
                        .files
                        .get("SKILL.md")
                        .context("Managed skill requires SKILL.md")?,
                )?;
                validate_skill(&operation.name, skill)?;
            }
            SkillAction::Archive => {
                ensure!(
                    operation.files.is_empty(),
                    "Archiving a managed skill cannot change files"
                );
                let skill = checked_mut(skills, operation)?;
                ensure!(!skill.archived, "Managed skill is already archived");
                skill.archived = true;
                skill.revision = next_revision(skill.revision)?;
            }
            SkillAction::Restore => {
                ensure!(
                    operation.files.is_empty(),
                    "Restoring a managed skill cannot change files"
                );
                let skill = checked_mut(skills, operation)?;
                ensure!(skill.archived, "Managed skill is already active");
                skill.archived = false;
                skill.revision = next_revision(skill.revision)?;
                validate_skill(&operation.name, skill)?;
            }
        }
    }
    Ok(())
}

fn checked_mut<'a>(
    skills: &'a mut BTreeMap<String, Skill>,
    operation: &Operation,
) -> Result<&'a mut Skill> {
    let expected = operation
        .expected_revision
        .context("Managed skill changes require the current revision")?;
    let skill = skills
        .get_mut(&operation.name)
        .context("Managed skill not found")?;
    if skill.revision != expected {
        return Err(SkillConflict::StaleRevision.into());
    }
    if skill.protected {
        return Err(SkillConflict::Protected.into());
    }
    Ok(skill)
}

fn changes(
    before: &BTreeMap<String, Skill>,
    after: &BTreeMap<String, Skill>,
    operations: &[Operation],
) -> Result<Vec<ReviewChange>> {
    operations
        .iter()
        .map(|operation| {
            let old = before.get(&operation.name);
            let new = after
                .get(&operation.name)
                .context("Managed skill proposal lost its target")?;
            let paths: BTreeSet<_> = old
                .into_iter()
                .flat_map(|skill| skill.files.keys())
                .chain(new.files.keys())
                .collect();
            let changed_files = paths
                .into_iter()
                .filter_map(|path| {
                    let prior = old.and_then(|skill| skill.files.get(path)).cloned();
                    let next = new.files.get(path).cloned();
                    (prior != next).then_some(ReviewFileChange {
                        path: path.clone(),
                        before: prior,
                        after: next,
                    })
                })
                .collect();
            Ok(ReviewChange {
                name: operation.name.clone(),
                base_revision: old.map(|skill| skill.revision),
                before_archived: old.map(|skill| skill.archived),
                archived: new.archived,
                changed_files,
            })
        })
        .collect()
}

fn validate_operations(operations: &[Operation]) -> Result<()> {
    ensure!(
        !operations.is_empty() && operations.len() <= MAX_OPERATIONS,
        "A managed skill proposal needs 1 to {MAX_OPERATIONS} operations"
    );
    let mut names = BTreeSet::new();
    for operation in operations {
        validate_name(&operation.name)?;
        ensure!(
            names.insert(operation.name.clone()),
            "A managed skill may appear only once in a proposal"
        );
        ensure!(
            operation.files.len() <= MAX_FILES,
            "Too many managed skill file changes"
        );
        let mut paths = BTreeSet::new();
        for edit in &operation.files {
            let path = match edit {
                FileEdit::Put { path, content } => {
                    validate_content(content)?;
                    path
                }
                FileEdit::Remove { path } => path,
            };
            validate_path(path)?;
            ensure!(
                paths.insert(path.clone()),
                "A managed skill file may change only once in a proposal"
            );
        }
    }
    Ok(())
}

fn edit_file(files: &mut BTreeMap<String, String>, edit: &FileEdit) -> Result<()> {
    match edit {
        FileEdit::Put { path, content } => put(files, path, content),
        FileEdit::Remove { path } => {
            ensure!(files.remove(path).is_some(), "Managed skill file not found");
            Ok(())
        }
    }
}

fn put(files: &mut BTreeMap<String, String>, path: &str, content: &str) -> Result<()> {
    validate_path(path)?;
    validate_content(content)?;
    ensure!(
        !files
            .keys()
            .any(|existing| existing.eq_ignore_ascii_case(path) && existing != path),
        "Managed skill paths differ only by case"
    );
    files.insert(path.into(), content.into());
    Ok(())
}

fn validate_skill(name: &str, skill: &Skill) -> Result<()> {
    ensure!(skill.revision > 0, "Managed skill revision is invalid");
    ensure!(
        skill.files.len() <= MAX_FILES,
        "Managed skill has too many files"
    );
    let mut total = 0usize;
    let mut folded_paths = BTreeSet::new();
    for (path, content) in &skill.files {
        validate_path(path)?;
        ensure!(
            folded_paths.insert(path.to_ascii_lowercase()),
            "Managed skill paths differ only by case"
        );
        validate_content(content)?;
        total = total
            .checked_add(content.len())
            .context("Managed skill is too large")?;
    }
    ensure!(total <= MAX_SKILL_BYTES, "Managed skill is too large");
    let main = skill
        .files
        .get("SKILL.md")
        .context("Managed skill requires SKILL.md")?;
    let description = frontmatter(name, main)?;
    ensure!(
        skill.description.is_empty() || skill.description == description,
        "Managed skill description disagrees with SKILL.md"
    );
    Ok(())
}

fn frontmatter(name: &str, text: &str) -> Result<String> {
    let mut lines = text.split_inclusive('\n');
    ensure!(
        lines
            .next()
            .is_some_and(|line| line.trim_end_matches(['\r', '\n']) == "---"),
        "SKILL.md must start with YAML frontmatter"
    );
    let mut header = String::new();
    let mut ended = false;
    for _ in 0..64 {
        let Some(line) = lines.next() else { break };
        if line.trim_end_matches(['\r', '\n']) == "---" {
            ended = true;
            break;
        }
        header.push_str(line);
        ensure!(header.len() <= 8192, "SKILL.md frontmatter is too large");
    }
    ensure!(ended, "SKILL.md frontmatter must end with ---");
    let body: String = lines.collect();
    ensure!(!body.trim().is_empty(), "SKILL.md body must not be empty");
    let yaml: Yaml =
        serde_yaml::from_str(&header).context("SKILL.md frontmatter is not valid YAML")?;
    let mapping = yaml
        .as_mapping()
        .context("SKILL.md frontmatter must be a YAML mapping")?;
    let value = |key: &str| {
        mapping
            .get(&Yaml::String(key.into()))
            .and_then(Yaml::as_str)
    };
    ensure!(
        value("name") == Some(name),
        "SKILL.md frontmatter name must match the managed skill name"
    );
    let description = value("description")
        .context("SKILL.md frontmatter requires a description")?
        .trim();
    ensure!(
        !description.is_empty()
            && description.chars().count() <= MAX_DESCRIPTION
            && !description.chars().any(char::is_control),
        "SKILL.md description is invalid"
    );
    Ok(description.into())
}

fn validate_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    ensure!(
        !name.is_empty()
            && name.len() <= MAX_NAME
            && bytes
                .first()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            && bytes.iter().all(|byte| byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(*byte, b'-' | b'_')),
        "Managed skill names use lowercase letters, digits, hyphens and underscores and must start with a letter or digit"
    );
    Ok(())
}

fn validate_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= MAX_PATH
            && !path.contains('\\')
            && !path.starts_with('/')
            && !path.ends_with('/')
            && !path.contains('\0')
            && !path.chars().any(char::is_control),
        "Invalid managed skill path"
    );
    if path == "SKILL.md" {
        return Ok(());
    }
    let mut parts = path.split('/');
    let Some(root) = parts.next() else {
        bail!("Invalid managed skill path")
    };
    ensure!(
        matches!(root, "references" | "templates" | "scripts" | "assets"),
        "Managed skill supporting files must be under references/, templates/, scripts/, or assets/"
    );
    let mut any = false;
    for part in parts {
        any = true;
        ensure!(
            !part.is_empty()
                && part != "."
                && part != ".."
                && !part.ends_with('.')
                && !reserved(part)
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')),
            "Invalid managed skill path"
        );
    }
    ensure!(any, "Managed skill supporting files must name a file");
    Ok(())
}

fn reserved(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || stem.strip_prefix("com").is_some_and(|number| {
            matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        })
        || stem.strip_prefix("lpt").is_some_and(|number| {
            matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        })
}

fn validate_content(content: &str) -> Result<()> {
    ensure!(
        content.len() <= MAX_FILE_BYTES && !content.contains('\0'),
        "Managed skill file is too large or contains NUL"
    );
    Ok(())
}

fn next_revision(value: u64) -> Result<u64> {
    value
        .checked_add(1)
        .context("Managed skill revision is exhausted")
}
fn validate_review_id(id: &str) -> Result<()> {
    ensure!(
        id.starts_with("ms-")
            && id.len() <= 96
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
        "Invalid managed skill review ID"
    );
    Ok(())
}
fn review_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    format!(
        "ms-{millis:016x}-{:08x}-{:016x}",
        std::process::id(),
        NEXT_REVIEW.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n")
    }
    fn create(name: &str) -> Operation {
        Operation {
            name: name.into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content: doc(name, "test skill", "Follow the procedure."),
            }],
        }
    }

    fn approve(store: &Store, operations: Vec<Operation>, origin: ProposalOrigin) -> ReviewSummary {
        let pending = store
            .propose_from(
                operations,
                ProposalSource {
                    origin,
                    session_id: Some("sessions/source".into()),
                },
            )
            .unwrap();
        store.resolve(&pending.id, &pending.revision, true).unwrap()
    }

    fn usage(source: SkillSource, id: &str, name: &str, revision: &str) -> SkillUse {
        SkillUse {
            source,
            id: id.into(),
            name: name.into(),
            revision: revision.into(),
        }
    }

    #[test]
    fn provenance_and_exact_read_counts_survive_reopen_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let seed = approve(&store, vec![create("learned")], ProposalOrigin::UserTaught);
        let base = store.read_snapshot("learned").unwrap();
        let refine = approve(
            &store,
            vec![Operation {
                name: base.skill.name,
                expected_revision: Some(base.skill.revision),
                action: SkillAction::Edit,
                files: vec![FileEdit::Put {
                    path: "references/notes.md".into(),
                    content: "Additional procedure.".into(),
                }],
            }],
            ProposalOrigin::Refined,
        );
        store.set_protected("learned", 2, true).unwrap();
        let installed = usage(
            SkillSource::Installed,
            "catalog:qa/learned",
            "learned",
            "hash",
        );
        let idle_installed = usage(
            SkillSource::Installed,
            "catalog:qa/other",
            "other",
            "unused",
        );
        let external = usage(
            SkillSource::External,
            "workspace:root:learned",
            "learned",
            "hash",
        );
        for used in [
            usage(SkillSource::Managed, "learned", "learned", "1"),
            usage(SkillSource::Managed, "learned", "learned", "1"),
            usage(SkillSource::Managed, "learned", "learned", "2"),
            external,
            installed.clone(),
        ] {
            store.record_use(used).unwrap();
        }

        let copy = tempfile::tempdir().unwrap();
        assert!(db::snapshot(dir.path(), &copy.path().join(db::FILE)).unwrap());
        for dir in [dir.path(), copy.path()] {
            let store = Store::new(dir);
            let installed = [installed.clone(), idle_installed.clone()];
            let graph = store
                .learning_graph(&installed, Some("learned"), 0, 1, 0, 32)
                .unwrap();
            assert_eq!(graph["total"], 3);
            assert_eq!(graph["next_offset"], 1);
            let managed = &graph["skills"][0];
            assert_eq!(managed["source"], "managed");
            assert_eq!(managed["origin"], "user_taught");
            assert_eq!(managed["revisions"][0]["review_id"], seed.id);
            assert_eq!(managed["revisions"][0]["session_id"], "sessions/source");
            assert_eq!(managed["revisions"][1]["review_id"], refine.id);
            assert_eq!(managed["revisions"][1]["origin"], "refined");
            assert_eq!(managed["revisions"][1]["actor"], "operator");
            assert_eq!(managed["revisions"][1]["preceding_revision"], "1");
            assert_eq!(managed["revisions"][2]["origin"], "operator");
            assert_eq!(managed["revisions"][2]["action"], "protect");
            assert_eq!(
                managed["revisions"][2]["review_id"],
                serde_json::Value::Null
            );
            let count: BTreeMap<_, _> = managed["usage"]
                .as_array()
                .unwrap()
                .iter()
                .map(|usage| {
                    (
                        usage["revision"].as_str().unwrap(),
                        usage["read_count"].as_i64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(count, BTreeMap::from([("1", 2), ("2", 1)]));
            let first = store
                .learning_graph(&installed, Some("learned"), 0, 1, 0, 1)
                .unwrap();
            assert_eq!(first["skills"][0]["revisions"].as_array().unwrap().len(), 1);
            assert_eq!(first["skills"][0]["usage"].as_array().unwrap().len(), 1);
            assert_eq!(first["skills"][0]["next_history_offset"], 1);
            let middle = store
                .learning_graph(&installed, Some("learned"), 0, 1, 1, 1)
                .unwrap();
            assert_eq!(middle["skills"][0]["revisions"][0]["revision"], "2");
            assert_eq!(middle["skills"][0]["next_history_offset"], 2);
            let final_page = store
                .learning_graph(&installed, Some("learned"), 0, 1, 2, 1)
                .unwrap();
            assert_eq!(final_page["skills"][0]["revisions"][0]["revision"], "3");
            assert!(
                final_page["skills"][0]["usage"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
            assert!(final_page["skills"][0]["next_history_offset"].is_null());
            let rest = store
                .learning_graph(&installed, Some("learned"), 1, 5, 0, 32)
                .unwrap();
            assert_eq!(rest["skills"][0]["source"], "installed");
            assert_eq!(rest["skills"][1]["source"], "external");
            assert_eq!(rest["skills"][1]["usage"][0]["read_count"], 1);
            let unused = store
                .learning_graph(&installed, Some("other"), 0, 1, 0, 32)
                .unwrap();
            assert_eq!(unused["skills"][0]["source"], "installed");
            assert!(unused["skills"][0]["usage"].as_array().unwrap().is_empty());
            assert!(!graph.to_string().contains("Additional procedure."));
        }
    }

    #[test]
    fn version_one_managed_data_and_pending_reviews_keep_unknown_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        approve(
            &store,
            vec![create("legacy")],
            ProposalOrigin::AgentAuthored,
        );
        let key = "1".repeat(64);
        let fingerprint = "a".repeat(64);
        let pending = store
            .propose_command(&key, &fingerprint, vec![create("queued")])
            .unwrap();
        // Reproduce the v1 schema after writing the unchanged managed document format.
        db::open(dir.path())
            .unwrap()
            .execute_batch(
                "DROP TABLE skill_proposal_sources;
             DROP TABLE skill_revision_history;
             DROP TABLE skill_curation;
             DROP TABLE skill_usage;
             DROP TABLE skill_curator;
             PRAGMA user_version = 1;",
            )
            .unwrap();

        let legacy = store
            .learning_graph(&[], Some("legacy"), 0, 1, 0, 32)
            .unwrap();
        assert_eq!(legacy["skills"][0]["origin"], "unknown");
        assert_eq!(legacy["skills"][0]["revisions"][0]["origin"], "unknown");
        assert_eq!(
            legacy["skills"][0]["revisions"][0]["changed_ms"],
            serde_json::Value::Null
        );
        let beyond_unknown = store
            .learning_graph(&[], Some("legacy"), 0, 1, 1, 1)
            .unwrap();
        assert!(
            beyond_unknown["skills"][0]["revisions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        let replay = store
            .propose_command_from(
                &key,
                &fingerprint,
                Vec::new(),
                ProposalSource {
                    origin: ProposalOrigin::AgentAuthored,
                    session_id: None,
                },
            )
            .unwrap();
        assert_eq!(replay.id, pending.id);
        store.resolve(&pending.id, &pending.revision, true).unwrap();
        store.set_protected("legacy", 1, true).unwrap();
        let legacy = store
            .learning_graph(&[], Some("legacy"), 0, 1, 0, 32)
            .unwrap();
        assert_eq!(legacy["skills"][0]["revisions"][0]["origin"], "unknown");
        assert_eq!(
            legacy["skills"][0]["revisions"][1]["preceding_revision"],
            "1"
        );
        let queued = store
            .learning_graph(&[], Some("queued"), 0, 1, 0, 32)
            .unwrap();
        assert_eq!(queued["skills"][0]["origin"], "unknown");
        assert_eq!(queued["skills"][0]["revisions"][0]["review_id"], pending.id);
        assert_eq!(queued["skills"][0]["revisions"][0]["origin"], "unknown");
    }

    const TEST_DAY_MS: i64 = 86_400_000;

    fn curator_policy() -> CuratorPolicy {
        CuratorPolicy {
            idle_seconds: 1,
            interval_seconds: 1,
            stale_days: 1,
            archive_days: 2,
        }
    }

    #[test]
    fn curator_skips_protected_pinned_pending_and_non_agent_skills_and_restarts_aging() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        approve(
            &store,
            [
                "quiet",
                "reused",
                "pinned",
                "locked",
                "pending",
                "read-once",
            ]
            .into_iter()
            .map(create)
            .collect(),
            ProposalOrigin::AgentAuthored,
        );
        approve(&store, vec![create("taught")], ProposalOrigin::UserTaught);
        let operator = store.propose(vec![create("operator")]).unwrap();
        store
            .resolve(&operator.id, &operator.revision, true)
            .unwrap();
        let original = store.read_snapshot("quiet").unwrap();
        store.set_pinned("pinned", 1, true).unwrap();
        assert!(
            store
                .set_pinned("pinned", 1, false)
                .unwrap_err()
                .is::<SkillConflict>()
        );
        store.set_protected("locked", 1, true).unwrap();
        store
            .propose(vec![Operation {
                name: "pending".into(),
                action: SkillAction::Archive,
                expected_revision: Some(1),
                files: Vec::new(),
            }])
            .unwrap();

        let now = chrono::Utc::now().timestamp_millis();
        let initial = store.curator_status(now).unwrap();
        assert_eq!(initial.policy, CuratorPolicy::default());
        assert_eq!(initial.next_run_ms, now + 7 * TEST_DAY_MS);
        assert_eq!(
            store
                .configure_curator(curator_policy(), now)
                .unwrap()
                .next_run_ms,
            now + 1_000
        );
        let first_pass = now + TEST_DAY_MS + 1_000;
        store
            .record_use_at(
                usage(SkillSource::Managed, "read-once", "read-once", "1"),
                now + TEST_DAY_MS,
            )
            .unwrap();
        store
            .record_use_at(
                usage(SkillSource::External, "quiet", "quiet", "hash"),
                first_pass,
            )
            .unwrap();
        assert!(
            store
                .curate_if_idle(first_pass, 0)
                .unwrap()
                .last_run_ms
                .is_none()
        );
        store.pause_curator(true, first_pass).unwrap();
        let store = Store::new(dir.path());
        assert!(store.curate_due(first_pass).unwrap().last_run_ms.is_none());
        store.pause_curator(false, first_pass).unwrap();
        let marked = store.curate_due(first_pass).unwrap();
        assert_eq!(marked.last_marked_stale, 2);
        assert_eq!(marked.last_archived, 0);
        assert!(store.read_snapshot("quiet").unwrap().skill.stale);
        assert_eq!(store.curate_due(first_pass + 999).unwrap(), marked);
        store
            .record_use_at(
                usage(SkillSource::Managed, "reused", "reused", "2"),
                first_pass + 1,
            )
            .unwrap();
        assert!(!store.read_snapshot("reused").unwrap().skill.stale);
        let second_pass = first_pass + TEST_DAY_MS;
        let status = store.curate_due(second_pass).unwrap();
        assert_eq!(status.last_archived, 1);
        assert_eq!(status.last_marked_stale, 1);
        assert!(!store.read_snapshot("reused").unwrap().skill.stale);
        assert!(store.read_snapshot("quiet").is_err());
        let archive = store.read("quiet", None, true).unwrap();
        assert_eq!(archive.skill.revision, 3);
        assert_eq!(archive.content, original.files["SKILL.md"]);
        assert!(
            store
                .restore_archived("quiet", 2, second_pass)
                .unwrap_err()
                .is::<SkillConflict>()
        );
        let restored = store.restore_archived("quiet", 3, second_pass).unwrap();
        assert_eq!(restored.revision, 4);
        assert!(!restored.stale);
        assert_eq!(store.read_snapshot("quiet").unwrap().files, original.files);
        store.curate_due(second_pass + 1_000).unwrap();
        let graph = store
            .learning_graph(&[], Some("quiet"), 0, 1, 0, 32)
            .unwrap();
        let history = &graph["skills"][0]["revisions"];
        assert_eq!(history[1]["reason"], "stale_age_reached");
        assert_eq!(history[2]["origin"], "curator");
        assert_eq!(history[2]["reason"], "archive_age_reached");
        assert_eq!(history[3]["origin"], "operator");
        for name in ["quiet", "taught", "operator", "locked", "pinned", "pending"] {
            assert!(!store.read_snapshot(name).unwrap().skill.stale, "{name}");
        }
    }

    #[test]
    fn due_pass_caps_mutations_and_continues_in_stable_name_order() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let targets = (0..34)
            .rev()
            .map(|i| create(&format!("target-{i:02}")))
            .collect::<Vec<_>>();
        for group in targets.chunks(MAX_OPERATIONS) {
            approve(&store, group.to_vec(), ProposalOrigin::AgentAuthored);
        }
        let now = chrono::Utc::now().timestamp_millis();
        store.configure_curator(curator_policy(), now).unwrap();
        let due = now + TEST_DAY_MS + 1_000;
        assert_eq!(store.curate_due(due).unwrap().last_marked_stale, 32);
        let skills = store.list(false).unwrap();
        assert_eq!(skills.iter().filter(|skill| skill.stale).count(), 32);
        assert!(skills[31].stale);
        assert!(!skills[32].stale);
        assert_eq!(store.curate_due(due + 1_000).unwrap().last_marked_stale, 2);
    }

    #[test]
    fn failed_pass_rolls_back_archive_provenance_content_and_cadence() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        approve(
            &store,
            vec![create("rollback")],
            ProposalOrigin::AgentAuthored,
        );
        let now = chrono::Utc::now().timestamp_millis();
        store.configure_curator(curator_policy(), now).unwrap();
        let stale = store.curate_due(now + TEST_DAY_MS + 1_000).unwrap();
        let graph = store
            .learning_graph(&[], Some("rollback"), 0, 1, 0, 32)
            .unwrap();
        let db = db::open(dir.path()).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_curator_archive BEFORE UPDATE ON skill_curator
             WHEN NEW.last_archived > 0 BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
        )
        .unwrap();
        let due = now + 2 * TEST_DAY_MS + 1_000;
        assert!(store.curate_due(due).is_err());
        assert_eq!(store.curator_status(due).unwrap(), stale);
        assert_eq!(
            store
                .learning_graph(&[], Some("rollback"), 0, 1, 0, 32)
                .unwrap(),
            graph
        );
        assert_eq!(store.read_snapshot("rollback").unwrap().skill.revision, 2);
        db.execute_batch("DROP TRIGGER fail_curator_archive")
            .unwrap();
        assert_eq!(store.curate_due(due).unwrap().last_archived, 1);
        assert!(store.read("rollback", None, true).unwrap().skill.archived);
    }

    #[test]
    fn command_review_replays_the_retained_proposal_and_status() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let key = "a".repeat(64);
        let fingerprint = "b".repeat(64);
        let different = "c".repeat(64);
        assert!(store.command_review(&key, &fingerprint).unwrap().is_none());
        assert!(store.propose_command(&key, &fingerprint, vec![]).is_err());
        assert!(store.command_review(&key, &fingerprint).unwrap().is_none());

        let original = store
            .propose_command(&key, &fingerprint, vec![create("original")])
            .unwrap();
        let document_revision = db::document_revision(root.path(), DOCUMENT).unwrap();
        let replayed = store
            .propose_command(&key, &fingerprint, vec![create("different")])
            .unwrap();
        assert_eq!(replayed.id, original.id);
        assert_eq!(replayed.revision, original.revision);
        assert_eq!(replayed.status, ReviewStatus::Pending);
        assert_eq!(replayed.skills, ["original"]);
        for error in [
            store.command_review(&key, &different).unwrap_err(),
            store
                .propose_command(&key, &different, vec![create("different")])
                .unwrap_err(),
        ] {
            assert_eq!(error.downcast_ref(), Some(&SkillRequestConflict));
        }
        assert_eq!(
            db::document_revision(root.path(), DOCUMENT).unwrap(),
            document_revision
        );
        assert_eq!(store.reviews().unwrap().len(), 1);
        assert!(store.list(false).unwrap().is_empty());
        store
            .resolve(&original.id, &original.revision, true)
            .unwrap();

        let reopened = Store::new(root.path());
        let settled = reopened
            .command_review(&key, &fingerprint)
            .unwrap()
            .unwrap();
        assert_eq!(settled.id, original.id);
        assert_eq!(settled.status, ReviewStatus::Approved);
        let replayed = reopened
            .propose_command(&key, &fingerprint, vec![])
            .unwrap();
        assert_eq!(replayed.id, original.id);
        assert_eq!(replayed.status, ReviewStatus::Approved);
        assert!(reopened.reviews().unwrap().is_empty());
        assert_eq!(reopened.list(false).unwrap()[0].name, "original");
    }

    fn consolidation_draft() -> Vec<Operation> {
        vec![
            Operation {
                name: "target".into(),
                action: SkillAction::Edit,
                expected_revision: None,
                files: vec![FileEdit::Put {
                    path: "references/merged.md".into(),
                    content: "Combined instructions.".into(),
                }],
            },
            Operation {
                name: "member".into(),
                action: SkillAction::Archive,
                expected_revision: None,
                files: vec![],
            },
        ]
    }

    #[test]
    fn consolidation_rechecks_selected_skills_that_the_draft_leaves_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        approve(
            &store,
            vec![
                create("target"),
                create("member"),
                create("context"),
                create("other"),
            ],
            ProposalOrigin::AgentAuthored,
        );
        let members = ["member".to_owned(), "context".to_owned()];
        let revisions = || {
            store
                .consolidation_inputs("target", &members)
                .unwrap()
                .into_iter()
                .map(|snapshot| (snapshot.skill.name, snapshot.skill.revision))
                .collect::<Vec<_>>()
        };
        let original = revisions();
        store.set_protected("context", 1, true).unwrap();
        assert_eq!(
            store
                .consolidation_inputs("target", &members)
                .unwrap_err()
                .downcast_ref(),
            Some(&SkillConflict::Protected)
        );
        assert_eq!(
            store
                .propose_consolidation("target", &original, consolidation_draft(), None)
                .unwrap_err()
                .downcast_ref(),
            Some(&SkillConflict::StaleRevision)
        );
        store.set_protected("context", 2, false).unwrap();

        let review = store
            .propose_consolidation("target", &revisions(), consolidation_draft(), None)
            .unwrap();
        assert!(
            store
                .consolidation_inputs("context", &["other".into()])
                .unwrap_err()
                .to_string()
                .contains("pending review")
        );
        let competing = store
            .propose(vec![Operation {
                name: "context".into(),
                action: SkillAction::Archive,
                expected_revision: Some(3),
                files: vec![],
            }])
            .unwrap();
        assert!(
            store
                .resolve(&review.id, &review.revision, true)
                .unwrap_err()
                .to_string()
                .contains("pending review")
        );
        store
            .resolve(&competing.id, &competing.revision, false)
            .unwrap();

        store.set_pinned("context", 3, true).unwrap();
        assert_eq!(
            store
                .resolve(&review.id, &review.revision, true)
                .unwrap_err()
                .downcast_ref(),
            Some(&SkillConflict::StaleRevision)
        );
        assert_eq!(store.read_snapshot("target").unwrap().skill.revision, 1);
        assert_eq!(store.read_snapshot("member").unwrap().skill.revision, 1);
    }

    #[test]
    fn approved_consolidation_preserves_ownership_and_restores_archived_files() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let mut member = create("member");
        member.files.push(FileEdit::Put {
            path: "references/details.md".into(),
            content: "Member-specific details.".into(),
        });
        approve(
            &store,
            vec![create("target"), member],
            ProposalOrigin::AgentAuthored,
        );
        let snapshots = store
            .consolidation_inputs("target", &["member".into()])
            .unwrap();
        assert_eq!(snapshots[0].skill.name, "target");
        let revisions: Vec<_> = snapshots
            .iter()
            .map(|snapshot| (snapshot.skill.name.clone(), snapshot.skill.revision))
            .collect();
        let key = "a".repeat(64);
        let fingerprint = "b".repeat(64);
        let review = store
            .propose_consolidation(
                "target",
                &revisions,
                consolidation_draft(),
                Some((&key, &fingerprint)),
            )
            .unwrap();
        store.resolve(&review.id, &review.revision, true).unwrap();
        let replay = store
            .propose_consolidation("target", &[], vec![], Some((&key, &fingerprint)))
            .unwrap();
        assert_eq!(replay.id, review.id);
        assert_eq!(replay.status, ReviewStatus::Approved);
        assert!(store.read_snapshot("member").is_err());
        for name in ["target", "member"] {
            let graph = store.learning_graph(&[], Some(name), 0, 10, 0, 10).unwrap();
            let record = &graph["skills"][0];
            assert_eq!(record["origin"], "agent_authored");
            assert_eq!(record["revisions"][1]["origin"], "consolidation");
        }
        store.restore_archived("member", 2, 0).unwrap();
        let restored = store
            .consolidation_inputs("target", &["member".into()])
            .unwrap();
        assert_eq!(restored[1].files, snapshots[1].files);
    }

    #[test]
    fn approved_multifile_skill_survives_reopen_and_archives_without_losing_files() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let mut operation = create("writer");
        operation.files.push(FileEdit::Put {
            path: "references/style.md".into(),
            content: "short sentences\n".into(),
        });
        let proposed = store.propose(vec![operation]).unwrap();
        assert_eq!(store.list(false).unwrap().len(), 0);
        store
            .resolve(&proposed.id, &proposed.revision, true)
            .unwrap();
        let reopened = Store::new(root.path());
        let saved = reopened
            .read("writer", Some("references/style.md"), false)
            .unwrap();
        assert_eq!(saved.content, "short sentences\n");
        let archived = reopened
            .propose(vec![Operation {
                name: "writer".into(),
                action: SkillAction::Archive,
                expected_revision: Some(saved.skill.revision),
                files: vec![],
            }])
            .unwrap();
        reopened
            .resolve(&archived.id, &archived.revision, true)
            .unwrap();
        assert!(reopened.list(false).unwrap().is_empty());
        let archived_skill = reopened
            .read("writer", Some("references/style.md"), true)
            .unwrap();
        let restored = reopened
            .propose(vec![Operation {
                name: "writer".into(),
                action: SkillAction::Restore,
                expected_revision: Some(archived_skill.skill.revision),
                files: vec![],
            }])
            .unwrap();
        reopened
            .resolve(&restored.id, &restored.revision, true)
            .unwrap();
        assert_eq!(
            reopened
                .read("writer", Some("references/style.md"), false)
                .unwrap()
                .content,
            "short sentences\n"
        );
    }

    #[test]
    fn competing_target_change_makes_multiskill_approval_stale_without_partial_writes() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let seed = store
            .propose(vec![create("alpha"), create("beta")])
            .unwrap();
        store.resolve(&seed.id, &seed.revision, true).unwrap();
        let rows = store.list(false).unwrap();
        let alpha = rows
            .iter()
            .find(|skill| skill.name == "alpha")
            .unwrap()
            .revision;
        let beta = rows
            .iter()
            .find(|skill| skill.name == "beta")
            .unwrap()
            .revision;
        let pending = store
            .propose(vec![
                Operation {
                    name: "alpha".into(),
                    action: SkillAction::Edit,
                    expected_revision: Some(alpha),
                    files: vec![FileEdit::Put {
                        path: "references/a.md".into(),
                        content: "a\n".into(),
                    }],
                },
                Operation {
                    name: "beta".into(),
                    action: SkillAction::Edit,
                    expected_revision: Some(beta),
                    files: vec![FileEdit::Put {
                        path: "references/b.md".into(),
                        content: "b\n".into(),
                    }],
                },
            ])
            .unwrap();
        let competing = store
            .propose(vec![Operation {
                name: "alpha".into(),
                action: SkillAction::Edit,
                expected_revision: Some(alpha),
                files: vec![FileEdit::Put {
                    path: "references/current.md".into(),
                    content: "current\n".into(),
                }],
            }])
            .unwrap();
        store
            .resolve(&competing.id, &competing.revision, true)
            .unwrap();
        let error = store
            .resolve(&pending.id, &pending.revision, true)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<SkillConflict>(),
            Some(&SkillConflict::StaleRevision)
        );
        assert!(store.read("beta", Some("references/b.md"), false).is_err());
        assert!(
            store
                .read("alpha", Some("references/current.md"), false)
                .is_ok()
        );
    }

    #[test]
    fn validation_and_protection_refuse_without_staging_or_writing() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let mut bad = create("bad");
        bad.files[0] = FileEdit::Put {
            path: "SKILL.md".into(),
            content: "---\nname: nope\ndescription: x\n---\nbody\n".into(),
        };
        assert!(store.propose(vec![bad]).is_err());
        assert!(store.reviews().unwrap().is_empty());
        let seed = store.propose(vec![create("guarded")]).unwrap();
        store.resolve(&seed.id, &seed.revision, true).unwrap();
        let skill = store.list(false).unwrap().pop().unwrap();
        let protected = store
            .set_protected("guarded", skill.revision, true)
            .unwrap();
        let error = store
            .propose(vec![Operation {
                name: "guarded".into(),
                action: SkillAction::Edit,
                expected_revision: Some(protected.revision),
                files: vec![FileEdit::Put {
                    path: "../bad".into(),
                    content: "bad".into(),
                }],
            }])
            .unwrap_err();
        assert!(
            error.to_string().contains("supporting files") || error.to_string().contains("Invalid")
        );
        let error = store
            .propose(vec![Operation {
                name: "guarded".into(),
                action: SkillAction::Archive,
                expected_revision: Some(protected.revision),
                files: vec![],
            }])
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<SkillConflict>(),
            Some(&SkillConflict::Protected)
        );
    }

    #[test]
    fn a_profile_snapshot_retains_pending_reviews_and_fences_competing_creates() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let first = store.propose(vec![create("snapshot")]).unwrap();
        let second = store.propose(vec![create("snapshot")]).unwrap();
        let reviewed_diff = store.review(&first.id).unwrap().changes;

        let restored_dir = tempfile::tempdir().unwrap();
        assert!(db::snapshot(root.path(), &restored_dir.path().join(db::FILE)).unwrap());
        let restored = Store::new(restored_dir.path());
        assert_eq!(restored.reviews().unwrap().len(), 2);
        assert!(restored.list(false).unwrap().is_empty());
        assert_eq!(restored.review(&first.id).unwrap().changes, reviewed_diff);
        restored.resolve(&first.id, &first.revision, true).unwrap();
        let conflict = restored
            .resolve(&second.id, &second.revision, true)
            .unwrap_err();
        assert_eq!(conflict.downcast_ref(), Some(&SkillConflict::StaleRevision));
        assert_eq!(restored.list(false).unwrap()[0].revision, 1);
        assert_eq!(
            restored.review(&second.id).unwrap().status,
            ReviewStatus::Pending
        );
    }

    #[test]
    fn settled_reviews_are_trimmed_without_evicting_new_queue_capacity() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::new(root.path());
        let mut ids = Vec::new();
        for index in 0..MAX_SETTLED_REVIEWS + 3 {
            let review = store
                .propose(vec![create(&format!("queued-{index}"))])
                .unwrap();
            store.resolve(&review.id, &review.revision, false).unwrap();
            ids.push(review.id);
        }
        assert!(
            store.review(&ids[0]).is_err(),
            "old settled review was retained forever"
        );
        assert!(store.review(ids.last().unwrap()).is_ok());
        let fresh = store.propose(vec![create("still-accepts-work")]).unwrap();
        assert_eq!(store.reviews().unwrap().len(), 1);
        store.resolve(&fresh.id, &fresh.revision, false).unwrap();
    }
}
