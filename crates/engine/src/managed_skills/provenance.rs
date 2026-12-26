//! Review sources, accepted revisions, and observed reads.
use super::{SkillAction, Store, curation, summary, validate_name};
use crate::db;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const UNKNOWN: &str = "unknown";
const OPERATOR: &str = "operator";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalOrigin {
    AgentAuthored,
    ProfileImport,
    UserTaught,
    Refined,
    Consolidation,
}

impl ProposalOrigin {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::AgentAuthored => "agent_authored",
            Self::ProfileImport => "profile_import",
            Self::UserTaught => "user_taught",
            Self::Refined => "refined",
            Self::Consolidation => "consolidation",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProposalSource {
    pub origin: ProposalOrigin,
    pub session_id: Option<String>,
}

pub(super) struct ReviewSource {
    pub(super) origin: String,
    session_id: Option<String>,
}

pub(super) fn record_proposal(
    db: &Transaction<'_>,
    id: &str,
    source: Option<&ProposalSource>,
) -> Result<()> {
    let origin = source.map_or(OPERATOR, |source| source.origin.as_str());
    let session_id = source.and_then(|source| source.session_id.as_deref());
    if let Some(session_id) = session_id {
        ensure!(
            valid_text(session_id, 512),
            "Invalid managed skill source session"
        );
    }
    db.execute(
        "INSERT INTO skill_proposal_sources (review_id, origin, session_id) VALUES (?1, ?2, ?3)",
        params![id, origin, session_id],
    )?;
    Ok(())
}

pub(super) fn resolve_proposal(db: &Transaction<'_>, id: &str) -> Result<ReviewSource> {
    let source = db
        .query_row(
            "SELECT origin, session_id FROM skill_proposal_sources WHERE review_id = ?1",
            [id],
            |row| {
                Ok(ReviewSource {
                    origin: row.get(0)?,
                    session_id: row.get(1)?,
                })
            },
        )
        .optional()?;
    db.execute(
        "DELETE FROM skill_proposal_sources WHERE review_id = ?1",
        [id],
    )?;
    Ok(source.unwrap_or(ReviewSource {
        origin: UNKNOWN.into(),
        session_id: None,
    }))
}

pub(super) struct RevisionEvent<'a> {
    action: &'static str,
    origin: &'a str,
    actor: &'static str,
    changed_ms: i64,
    review_id: Option<&'a str>,
    session_id: Option<&'a str>,
    reason: Option<&'static str>,
}

impl<'a> RevisionEvent<'a> {
    pub(super) fn approved(
        action: SkillAction,
        source: &'a ReviewSource,
        review_id: &'a str,
        changed_ms: i64,
    ) -> Self {
        let action = match action {
            SkillAction::Create => "create",
            SkillAction::Edit => "edit",
            SkillAction::Archive => "archive",
            SkillAction::Restore => "restore",
        };
        Self {
            action,
            origin: &source.origin,
            actor: OPERATOR,
            changed_ms,
            review_id: Some(review_id),
            session_id: source.session_id.as_deref(),
            reason: None,
        }
    }

    pub(super) fn operator(action: &'static str, changed_ms: i64) -> Self {
        Self {
            action,
            origin: OPERATOR,
            actor: OPERATOR,
            changed_ms,
            review_id: None,
            session_id: None,
            reason: None,
        }
    }

    pub(super) fn curator(action: &'static str, reason: &'static str, changed_ms: i64) -> Self {
        Self {
            action,
            origin: "curator",
            actor: "curator",
            changed_ms,
            review_id: None,
            session_id: None,
            reason: Some(reason),
        }
    }
}

pub(super) fn record_revision(
    db: &Transaction<'_>,
    name: &str,
    preceding: Option<u64>,
    revision: u64,
    event: RevisionEvent<'_>,
) -> Result<()> {
    let preceding = preceding.map(|rev| rev.to_string());
    if let Some(before) = &preceding {
        // The first post-migration change may rely on an existing revision about which the
        // previous schema stored no reliable authorship, action or date.
        db.execute(
            "INSERT OR IGNORE INTO skill_revision_history (name, revision, action, origin, actor)
             VALUES (?1, ?2, 'existing', 'unknown', 'unknown')",
            params![name, before],
        )?;
    }
    db.execute(
        "INSERT INTO skill_revision_history
         (name, revision, preceding_revision, action, origin, actor, changed_ms, review_id, session_id, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            name, revision.to_string(), preceding, event.action, event.origin, event.actor,
            event.changed_ms, event.review_id, event.session_id, event.reason,
        ],
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    Managed,
    Installed,
    External,
}

impl SkillSource {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::Installed => "installed",
            Self::External => "external",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkillUse {
    pub source: SkillSource,
    pub id: String,
    pub name: String,
    pub revision: String,
}

// Only the worker running the contention regression alters its next
// connection's busy handler. Other tests keep the normal database timeout.
#[cfg(test)]
std::thread_local! {
    static USAGE_BUSY: std::cell::Cell<Option<fn(i32) -> bool>> = const { std::cell::Cell::new(None) };
}

impl Store {
    #[cfg(test)]
    pub(crate) fn on_next_usage_busy(callback: fn(i32) -> bool) {
        USAGE_BUSY.set(Some(callback));
    }

    /// Record only content that was successfully supplied to the harness.
    pub fn record_use(&self, usage: SkillUse) -> Result<()> {
        self.record_use_at(usage, chrono::Utc::now().timestamp_millis())
    }

    pub(super) fn record_use_at(&self, usage: SkillUse, now_ms: i64) -> Result<()> {
        self.record_checked_at(&usage, now_ms, || Ok(()))
    }

    /// Acquire the writer before final authorization. The authorization guards
    /// stay alive through commit, including when the usage row already exists.
    pub(crate) fn record_checked_at<G>(
        &self,
        usage: &SkillUse,
        now_ms: i64,
        authorize: impl FnOnce() -> Result<G>,
    ) -> Result<()> {
        if usage.source == SkillSource::Managed {
            validate_name(&usage.name)?;
            ensure!(
                usage.id == usage.name
                    && usage.revision.parse::<u64>().is_ok_and(|revision| {
                        revision > 0 && revision.to_string() == usage.revision
                    }),
                "Invalid managed skill usage identity"
            );
        } else {
            ensure!(
                valid_text(&usage.id, 1024)
                    && valid_text(&usage.name, 512)
                    && valid_text(&usage.revision, 128),
                "Invalid skill usage identity"
            );
        }
        let mut db = db::open(&self.root)?;
        #[cfg(test)]
        if let Some(callback) = USAGE_BUSY.take() {
            db.busy_handler(Some(callback))?;
        }
        let change = db::writing(&mut db)?;
        let _access = authorize()?;
        change.execute(
            "INSERT INTO skill_usage
             (source, id, revision, name, read_count, first_used_ms, last_used_ms)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5)
             ON CONFLICT (source, id, revision) DO UPDATE SET
                read_count = read_count + (read_count < 9223372036854775807),
                first_used_ms = min(first_used_ms, excluded.first_used_ms),
                last_used_ms = max(last_used_ms, excluded.last_used_ms)",
            params![
                usage.source.as_str(),
                usage.id,
                usage.revision,
                usage.name,
                now_ms
            ],
        )?;
        change.commit()?;
        Ok(())
    }

    pub fn learning_graph(
        &self,
        installed: &[SkillUse],
        name: Option<&str>,
        offset: usize,
        limit: usize,
        history_offset: usize,
        history_limit: usize,
    ) -> Result<Value> {
        ensure!(
            (1..=100).contains(&limit),
            "Skill graph limit must be 1 to 100"
        );
        ensure!(
            (1..=100).contains(&history_limit),
            "Skill graph history limit must be 1 to 100"
        );
        let history = HistoryPage {
            offset: i64::try_from(history_offset)
                .context("Skill graph history offset is too large")?,
            limit: history_limit,
        };
        self.read_library(|library, db| {
            let mut items = observed_sources(db, name)?;
            for item in installed.iter().filter(|item| {
                item.source == SkillSource::Installed && name.is_none_or(|name| name == item.name)
            }) {
                items.insert(
                    (item.source, item.id.clone()),
                    (item.name.clone(), item.revision.clone()),
                );
            }
            for (id, skill) in &library.skills {
                if name.is_none_or(|name| name == id) {
                    items.insert(
                        (SkillSource::Managed, id.clone()),
                        (id.clone(), skill.revision.to_string()),
                    );
                }
            }

            let states = curation::load_states(db, name)?;
            let total = items.len();
            let mut skills = Vec::new();
            for ((source, id), (name, revision)) in items.into_iter().skip(offset).take(limit) {
                let (usage, more_usage) = history.trim(usage_history(db, source, &id, history)?);
                if let Some(skill) = (source == SkillSource::Managed).then(|| &library.skills[&id])
                {
                    let state = states.get(&id);
                    let summary = summary(&name, skill, state);
                    let (revisions, more_revisions) =
                        history.trim(revision_history(db, &id, skill.revision, history)?);
                    skills.push(json!({
                        "source": source, "id": id, "name": name, "revision": revision,
                        "origin": state.map_or(UNKNOWN, |state| state.origin.as_str()),
                        "archived": summary.archived, "protected": summary.protected,
                        "pinned": summary.pinned, "stale": summary.stale,
                        "revisions": revisions, "usage": usage,
                        "next_history_offset": history.next_offset(more_usage || more_revisions),
                    }));
                } else {
                    skills.push(json!({
                        "source": source, "id": id, "name": name, "revision": revision,
                        "revisions": [], "usage": usage,
                        "next_history_offset": history.next_offset(more_usage),
                    }));
                }
            }
            let next_offset = offset.saturating_add(skills.len());
            Ok(json!({
                "skills": skills, "offset": offset, "limit": limit, "total": total,
                "next_offset": (next_offset < total).then_some(next_offset),
                "history_offset": history_offset, "history_limit": history_limit,
            }))
        })
    }
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

type ObservedSkills = BTreeMap<(SkillSource, String), (String, String)>;

fn observed_sources(db: Option<&Connection>, name: Option<&str>) -> Result<ObservedSkills> {
    let Some(db) = db else {
        return Ok(BTreeMap::new());
    };
    let mut query = db.prepare(
        "SELECT source, id, name, revision FROM (
            SELECT source, id, name, revision,
                row_number() OVER (PARTITION BY source, id ORDER BY last_used_ms DESC, revision) AS rank
            FROM skill_usage WHERE source IN ('installed', 'external') AND (?1 IS NULL OR name = ?1)
         ) WHERE rank = 1",
    )?;
    Ok(query
        .query_map([name], |row| {
            let source = match row.get::<_, String>(0)?.as_str() {
                "installed" => SkillSource::Installed,
                _ => SkillSource::External,
            };
            Ok(((source, row.get(1)?), (row.get(2)?, row.get(3)?)))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[derive(Serialize)]
struct Usage {
    revision: String,
    read_count: i64,
    first_used_ms: i64,
    last_used_ms: i64,
}

#[derive(Clone, Copy)]
struct HistoryPage {
    offset: i64,
    limit: usize,
}

impl HistoryPage {
    fn lookahead_limit(self) -> i64 {
        // The request bounds the page at 100 rows.
        self.limit as i64 + 1
    }

    fn trim<T>(self, mut rows: Vec<T>) -> (Vec<T>, bool) {
        let has_more = rows.len() > self.limit;
        rows.truncate(self.limit);
        (rows, has_more)
    }

    fn next_offset(self, has_more: bool) -> Option<i64> {
        has_more.then(|| self.offset.saturating_add(self.limit as i64))
    }
}

fn usage_history(
    db: Option<&Connection>,
    source: SkillSource,
    id: &str,
    page: HistoryPage,
) -> Result<Vec<Usage>> {
    let Some(db) = db else { return Ok(Vec::new()) };
    let mut query = db.prepare(
        "SELECT revision, read_count, first_used_ms, last_used_ms
         FROM skill_usage WHERE source = ?1 AND id = ?2
         ORDER BY last_used_ms DESC, revision LIMIT ?3 OFFSET ?4",
    )?;
    Ok(query
        .query_map(
            params![source.as_str(), id, page.lookahead_limit(), page.offset],
            |row| {
                Ok(Usage {
                    revision: row.get(0)?,
                    read_count: row.get(1)?,
                    first_used_ms: row.get(2)?,
                    last_used_ms: row.get(3)?,
                })
            },
        )?
        .collect::<rusqlite::Result<_>>()?)
}

#[derive(Serialize)]
struct Revision {
    revision: String,
    preceding_revision: Option<String>,
    action: String,
    origin: String,
    actor: String,
    changed_ms: Option<i64>,
    review_id: Option<String>,
    session_id: Option<String>,
    reason: Option<String>,
}

fn revision_history(
    db: Option<&Connection>,
    name: &str,
    revision: u64,
    page: HistoryPage,
) -> Result<Vec<Revision>> {
    let db = db.context("Managed skill history requires a profile database")?;
    let mut query = db.prepare(
        "SELECT revision, preceding_revision, action, origin, actor, changed_ms, review_id, session_id, reason
         FROM skill_revision_history WHERE name = ?1 ORDER BY length(revision), revision
         LIMIT ?2 OFFSET ?3",
    )?;
    let mut records = query
        .query_map(params![name, page.lookahead_limit(), page.offset], |row| {
            Ok(Revision {
                revision: row.get(0)?,
                preceding_revision: row.get(1)?,
                action: row.get(2)?,
                origin: row.get(3)?,
                actor: row.get(4)?,
                changed_ms: row.get(5)?,
                review_id: row.get(6)?,
                session_id: row.get(7)?,
                reason: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if page.offset == 0 && records.is_empty() {
        records.push(Revision {
            revision: revision.to_string(),
            preceding_revision: None,
            action: "existing".into(),
            origin: UNKNOWN.into(),
            actor: UNKNOWN.into(),
            changed_ms: None,
            review_id: None,
            session_id: None,
            reason: None,
        });
    }
    Ok(records)
}
