//! Project membership for stored conversations: moving a chat into another project, or out of
//! every project. The chat keeps its directory, transcript, attachments and branch lineage, so
//! moving it never changes which files it owns. The workspace a chat runs in, the project
//! instructions it reads and the project its memory belongs to follow the destination the next time
//! it is opened.
use super::{Library, SessionSummary, ensure_project, find_session_mut, now};
use anyhow::{Result, ensure};

impl Library {
    /// Move `id` to `project`, or out of every project with `None`.
    ///
    /// Only the catalog's project reference changes: the conversation directory, its transcript,
    /// attachments, title, creation time, activity time and branch lineage stay as they were, so a
    /// moved chat keeps its place in the sidebar and its branches still resolve their parent.
    /// [`Library::workspace_for_session`] answers the destination project's folder afterwards, so a
    /// closed chat runs in the new workspace and reads its project instructions when it is opened
    /// again.
    pub fn move_session(&self, id: &str, project: Option<&str>) -> Result<SessionSummary> {
        self.with_catalog(true, |catalog| {
            if let Some(destination) = project {
                ensure_project(catalog, destination)?;
            }
            let session = find_session_mut(catalog, id)?;
            ensure!(
                session.bot.is_none(),
                "A bot chat belongs to its roster, not to a project"
            );
            if session.project_id.as_deref() == project {
                return Ok(self.summary(session));
            }
            session.project_id = project.map(str::to_owned);
            session.updated_at = now();
            Ok(self.summary(session))
        })
    }
}

#[cfg(test)]
mod tests;
