//! Earlier revisions of a managed skill's files, and rolling a skill back to one.
//!
//! Approving a change to a skill's files keeps a copy of the files before and after it. A
//! revision that changes only the skill's state, such as protecting it, keeps no copy: it holds
//! the files of the latest copy before it. A rollback is an ordinary edit proposal, so it waits
//! for review like any other change.
use super::{FileEdit, Operation, ReviewSummary, SkillAction, Store, validate_name};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use std::collections::BTreeMap;

/// Keep a copy of the files `name` holds at `revision`. An existing copy is kept as it is.
pub(super) fn keep_files(
    change: &Transaction<'_>,
    name: &str,
    revision: u64,
    files: &BTreeMap<String, String>,
) -> Result<()> {
    change.execute(
        "INSERT OR IGNORE INTO skill_revision_files (name, revision, files) VALUES (?1, ?2, ?3)",
        params![name, revision.to_string(), serde_json::to_string(files)?],
    )?;
    Ok(())
}

/// The files `name` held at `revision`, if a copy from then or before it is kept.
fn files_at(
    db: &Connection,
    name: &str,
    revision: u64,
) -> Result<Option<BTreeMap<String, String>>> {
    let files: Option<String> = db
        .query_row(
            "SELECT files FROM skill_revision_files
             WHERE name = ?1 AND CAST(revision AS INTEGER) <= ?2
             ORDER BY CAST(revision AS INTEGER) DESC LIMIT 1",
            params![name, revision as i64],
            |row| row.get(0),
        )
        .optional()?;
    files
        .map(|files| serde_json::from_str(&files).context("A saved skill revision is damaged"))
        .transpose()
}

impl Store {
    /// Propose returning the active skill `name` to the files it held at an earlier `revision`.
    /// Nothing changes until the review is approved, and approval fails if the skill has changed
    /// since.
    pub fn propose_rollback(&self, name: &str, revision: u64) -> Result<ReviewSummary> {
        validate_name(name)?;
        let operation = self.read_library(|library, db| {
            let skill = library.skill(name, false)?;
            ensure!(
                revision < skill.revision,
                "Choose a revision of {name} before its current revision {}",
                skill.revision
            );
            let earlier = match db {
                Some(db) => files_at(db, name, revision)?,
                None => None,
            }
            .with_context(|| format!("No copy of {name} at revision {revision} is kept"))?;
            let mut files: Vec<FileEdit> = earlier
                .iter()
                .filter(|(path, content)| skill.files.get(*path) != Some(*content))
                .map(|(path, content)| FileEdit::Put {
                    path: path.clone(),
                    content: content.clone(),
                })
                .collect();
            files.extend(
                skill
                    .files
                    .keys()
                    .filter(|path| !earlier.contains_key(*path))
                    .map(|path| FileEdit::Remove { path: path.clone() }),
            );
            ensure!(
                !files.is_empty(),
                "{name} already holds the files of revision {revision}"
            );
            Ok(Operation {
                name: name.to_owned(),
                action: SkillAction::Edit,
                expected_revision: Some(skill.revision),
                files,
            })
        })?;
        self.propose(vec![operation])
    }
}

#[cfg(test)]
mod tests;
