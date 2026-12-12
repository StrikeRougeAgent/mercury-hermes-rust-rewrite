//! Branches: a new conversation that starts as a copy of another one up to a chosen turn. The
//! parent is only read, so its turns, files and lineage stay as they were, and each branch keeps
//! its own transcript, attachments and project from then on.
use super::{Library, SessionRecord, SessionSource, SessionSummary, find_session, normalize_title};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

/// Where a branch came from: its parent conversation and how many of the parent's turns it began
/// with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BranchOrigin {
    pub session: String,
    pub turns: usize,
}

impl Library {
    /// Start a branch of `id` that keeps its first `keep_turns` turns, in the same project.
    pub fn branch_session(
        &self,
        id: &str,
        keep_turns: usize,
        title: Option<&str>,
    ) -> Result<SessionSummary> {
        self.with_catalog(true, |catalog| {
            let parent = find_session(catalog, id)?;
            ensure!(parent.bot.is_none(), "A bot chat cannot be branched");
            let parent_directory = self.checked_directory(id)?;
            let (mut history, _) = hermes_engine::saved_conversation(&parent_directory)?
                .context("This conversation has no saved transcript to branch from")?;
            ensure!(
                keep_turns <= history.turns.len(),
                "This conversation has only {} turns",
                history.turns.len()
            );
            history.rewind(keep_turns);
            ensure!(
                history
                    .turns
                    .iter()
                    .all(|turn| turn.status != hermes_engine::Status::Running),
                "Wait for the running turn to finish before branching from it"
            );
            let title = title
                .map(normalize_title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| normalize_title(&format!("{} · branch", parent.title)));
            let mut record = self.new_record(
                parent.project_id.as_deref(),
                Some(&title),
                SessionSource::Native,
            );
            record.branched_from = Some(BranchOrigin {
                session: id.to_owned(),
                turns: keep_turns,
            });
            record.parent_id = Some(id.to_owned());
            record.member_readable = parent.member_readable;
            if keep_turns > 0 {
                record.last_active = Some(record.created_at.clone());
            }
            let directory = self.create_directory(&record.id)?;
            let created = copy_attachments(&parent_directory, &directory)
                .and_then(|()| hermes_engine::create_conversation(&directory, &history));
            if let Err(error) = created {
                let _ = fs::remove_dir_all(&directory);
                return Err(error);
            }
            let summary = self.summary(&record);
            catalog.sessions.push(record);
            Ok(summary)
        })
    }

    /// The conversation `id` was branched from, if it is a branch.
    pub fn branch_origin(&self, id: &str) -> Result<Option<BranchOrigin>> {
        self.with_catalog(false, |catalog| {
            Ok(find_session(catalog, id)?.branched_from.clone())
        })
    }

    /// The conversations branched from `id`, oldest first.
    pub fn branches(&self, id: &str) -> Result<Vec<SessionSummary>> {
        self.with_catalog(false, |catalog| {
            find_session(catalog, id)?;
            let mut children: Vec<&SessionRecord> = catalog
                .sessions
                .iter()
                .filter(|record| {
                    record
                        .branched_from
                        .as_ref()
                        .is_some_and(|origin| origin.session == id)
                })
                .collect();
            children.sort_by(|a, b| a.created_at.cmp(&b.created_at));
            Ok(children
                .into_iter()
                .map(|record| self.summary(record))
                .collect())
        })
    }
}

/// Copy the parent's stored attachment files, so the branch never reads or changes the parent's.
fn copy_attachments(parent: &Path, branch: &Path) -> Result<()> {
    let source = parent.join("attachments");
    let entries = match fs::read_dir(&source) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("Could not read the conversation's attachments"),
    };
    let target = branch.join("attachments");
    fs::create_dir_all(&target)?;
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            fs::copy(entry.path(), target.join(entry.file_name()))
                .context("Could not copy an attachment into the branch")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
