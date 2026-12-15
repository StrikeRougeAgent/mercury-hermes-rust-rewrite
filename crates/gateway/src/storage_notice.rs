//! What a client is told when a turn's durable write fails.
//!
//! A streamed reply is already on the client's screen when the gateway commits it. If that commit
//! fails, the client must not present the reply as saved, and it must not offer a resume that would
//! come back without it. Both the machine-readable code and the recovery guidance live here so the
//! gateway's error frame, its logs and native clients agree on what happened.

/// Why a durable write failed, in terms a person can act on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Cause {
    DiskFull,
    Locked,
    ReadOnly,
    Corrupt,
    Unavailable,
}

impl Cause {
    /// Stable identifier a client may key its own UI on.
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::DiskFull => "disk_full",
            Self::Locked => "storage_locked",
            Self::ReadOnly => "storage_readonly",
            Self::Corrupt => "storage_corrupt",
            Self::Unavailable => "storage_unavailable",
        }
    }

    /// What the reader can do about it. Never promises that the reply can be recovered.
    fn action(self) -> &'static str {
        match self {
            Self::DiskFull => "Free disk space on the profile volume, then send the message again.",
            Self::Locked => "Wait for the other process using this profile, then send the message again.",
            Self::ReadOnly => "Check that this profile's folder is writable, then send the message again.",
            Self::Corrupt => "Run the profile's storage check or repair before sending again.",
            Self::Unavailable => "Check this profile's storage access, then send the message again.",
        }
    }
}

/// Classify a failed conversation commit. Storage errors arrive wrapped in context, so the whole
/// chain is read; an error nothing recognizes stays `Unavailable` rather than claiming a cause.
pub(super) fn cause(error: &anyhow::Error) -> Cause {
    for error in error.chain() {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::StorageFull => return Cause::DiskFull,
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
                    return Cause::ReadOnly
                }
                std::io::ErrorKind::WouldBlock => return Cause::Locked,
                _ => {}
            }
        }
        let text = error.to_string().to_ascii_lowercase();
        if text.contains("locked") {
            return Cause::Locked;
        }
        if text.contains("no space") || (text.contains("disk") && text.contains("full")) {
            return Cause::DiskFull;
        }
        if text.contains("readonly") || text.contains("read-only") || text.contains("permission denied") {
            return Cause::ReadOnly;
        }
        if text.contains("malformed") || text.contains("not a database") {
            return Cause::Corrupt;
        }
    }
    Cause::Unavailable
}

/// What a client shows for a reply that streamed but could not be saved.
pub(super) fn unsaved_warning(cause: Cause) -> String {
    format!(
        "This reply was not saved, so resuming this session later would not bring it back. {}",
        cause.action()
    )
}

/// The conversation is durable; only its catalog row lagged behind.
pub(super) fn catalog_warning() -> &'static str {
    "The conversation was saved. Only its catalog entry could not be updated, so the chat list may show an older title or time until it is refreshed."
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    const CAUSES: [Cause; 5] = [
        Cause::DiskFull,
        Cause::Locked,
        Cause::ReadOnly,
        Cause::Corrupt,
        Cause::Unavailable,
    ];

    fn io(kind: ErrorKind) -> anyhow::Error {
        anyhow::Error::new(Error::from(kind)).context("Could not save the conversation")
    }

    fn text(message: &str) -> Cause {
        cause(&anyhow::anyhow!("{message}").context("Could not save the conversation"))
    }

    #[test]
    fn every_cause_has_its_own_code_and_recovery() {
        let codes: Vec<_> = CAUSES.iter().map(|cause| cause.code()).collect();
        assert_eq!(
            codes,
            ["disk_full", "storage_locked", "storage_readonly", "storage_corrupt", "storage_unavailable"],
            "a client keys on these codes, so two causes must never share one"
        );
        for cause in CAUSES {
            let warning = unsaved_warning(cause);
            assert!(warning.starts_with("This reply was not saved"), "{warning}");
            assert!(!cause.action().is_empty());
            assert!(warning.ends_with(cause.action()), "{warning}");
        }
    }

    #[test]
    fn an_error_is_classified_by_its_io_kind_first() {
        assert_eq!(cause(&io(ErrorKind::StorageFull)), Cause::DiskFull);
        assert_eq!(cause(&io(ErrorKind::PermissionDenied)), Cause::ReadOnly);
        assert_eq!(cause(&io(ErrorKind::ReadOnlyFilesystem)), Cause::ReadOnly);
        assert_eq!(cause(&io(ErrorKind::WouldBlock)), Cause::Locked);
        assert_eq!(cause(&io(ErrorKind::Other)), Cause::Unavailable);
    }

    #[test]
    fn sqlite_text_names_the_cause_it_reports() {
        assert_eq!(text("database is locked"), Cause::Locked);
        assert_eq!(text("database table is locked"), Cause::Locked);
        assert_eq!(text("database or disk is full"), Cause::DiskFull);
        assert_eq!(text("no space left on device"), Cause::DiskFull);
        assert_eq!(text("disk full"), Cause::DiskFull);
        assert_eq!(text("a buffer is full"), Cause::Unavailable);
        assert_eq!(text("attempt to write a readonly database"), Cause::ReadOnly);
        assert_eq!(text("permission denied"), Cause::ReadOnly);
        assert_eq!(text("database disk image is malformed"), Cause::Corrupt);
        assert_eq!(text("file is not a database"), Cause::Corrupt);
        // An I/O error alone names no cause; claiming a full disk would be a guess.
        assert_eq!(text("disk I/O error"), Cause::Unavailable);
        assert_eq!(text("something else broke"), Cause::Unavailable);
    }

    #[test]
    fn the_catalog_warning_says_the_conversation_was_saved() {
        assert!(catalog_warning().starts_with("The conversation was saved."));
    }
}
