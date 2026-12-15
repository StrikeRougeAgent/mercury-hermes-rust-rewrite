//! `prompt.history.list` / `prompt.history.add`: the profile's typed-prompt history.
//!
//! The classic CLI and the TUI keep every prompt the owner typed in
//! `<profile home>/.hermes_history` (prompt_toolkit's `FileHistory` format) and complete new
//! input from it. Desktop reads and appends the same file through the owner, so a prompt typed
//! on any surface completes on every other. It spans every chat, so only the machine owner
//! reads it: a peer, a bot or a governed member never does.
use super::*;
use crate::permissions::EffectActor;

/// Newest unique entries returned; a suggestion of a huge paste helps no one.
const MAX_ENTRIES: usize = 1000;
const MAX_ENTRY_CHARS: usize = 2000;
const HISTORY_FILE: &str = ".hermes_history";

/// Whether this connection speaks for the machine owner. The file spans every chat, so a
/// member, a delegated peer, a scoped grant or gateway-produced work is refused.
fn owner_only(actor: &EffectActor) -> bool {
    matches!(actor, EffectActor::Operator { .. })
}

/// Reject a parameter the method does not declare (upstream answers `invalid_params`).
fn reject_unknown(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    match object
        .keys()
        .find(|key| !allowed.contains(&key.as_str()))
    {
        Some(key) => Err(RpcError::invalid(format!("unknown parameter {key}"))),
        None => Ok(()),
    }
}

/// Entries a client may see, newest first: trimmed, non-empty, unique, bounded in size and count.
///
/// `FileHistory` stores one `# <timestamp>` line per entry followed by a `+`-prefixed line for
/// every line of the prompt. It reads the file forward and reverses at the end, so the parser
/// here does the same: a `#` line ends the entry being collected, malformed lines are ignored,
/// and the collected entries are reversed to newest first.
fn parse_history(text: &str) -> Vec<String> {
    let mut stored: Vec<String> = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.starts_with('#') {
            stored.push(lines.join("\n"));
            lines.clear();
        } else if let Some(line) = line.strip_prefix('+') {
            lines.push(line);
        }
    }
    stored.push(lines.join("\n"));
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for entry in stored.into_iter().rev() {
        let entry = entry.trim();
        if entry.is_empty() || entry.chars().count() > MAX_ENTRY_CHARS || !seen.insert(entry.to_owned()) {
            continue;
        }
        entries.push(entry.to_owned());
        if entries.len() == MAX_ENTRIES {
            break;
        }
    }
    entries
}

/// The record to append for `text`, or `None` when the newest stored entry is already `text`.
///
/// `text` is trimmed by the caller, matching upstream: the CLI never stores the same prompt
/// twice in a row, and neither does Desktop.
fn history_record(existing: &str, text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if parse_history(existing).first().is_some_and(|newest| newest == text) {
        return None;
    }
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.6f");
    let mut record = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        record.push('\n');
    }
    record.push_str(&format!("# {stamp}\n"));
    for line in text.lines() {
        record.push('+');
        record.push_str(line);
        record.push('\n');
    }
    record.push('\n');
    Some(record)
}

fn read_entries(path: &Path) -> std::io::Result<Vec<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(parse_history(&text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Append one record with a single write so two clients cannot interleave halves of it.
fn append_entry(path: &Path, text: &str) -> std::io::Result<bool> {
    use std::io::Write;
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let Some(record) = history_record(&existing, text) else {
        return Ok(false);
    };
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(record.as_bytes())?;
    file.flush()?;
    Ok(true)
}

impl Shared {
    fn prompt_history_path(&self) -> PathBuf {
        self.library.root().join(HISTORY_FILE)
    }

    pub(super) async fn prompt_history_list(&self, params: &Value, peer: &Peer) -> RpcResult {
        if !owner_only(&peer.effect_actor()) {
            return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
        }
        reject_unknown(params, &["profile"])?;
        let path = self.prompt_history_path();
        let entries = blocking(move || read_entries(&path).map_err(anyhow::Error::from)).await?;
        Ok(json!({"entries": entries}))
    }

    pub(super) async fn prompt_history_add(&self, params: &Value, peer: &Peer) -> RpcResult {
        if !owner_only(&peer.effect_actor()) {
            return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
        }
        reject_unknown(params, &["profile", "text"])?;
        let text = required_string(params, "text")?.trim().to_owned();
        let path = self.prompt_history_path();
        blocking(move || append_entry(&path, &text).map_err(anyhow::Error::from)).await?;
        Ok(json!({"ok": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> String {
        format!("# 2026-01-01 00:00:00.000000\n{}\n\n", text.lines().map(|line| format!("+{line}\n")).collect::<String>())
    }

    #[test]
    fn history_lists_newest_unique_entries_and_skips_oversized_ones() {
        let long = "x".repeat(MAX_ENTRY_CHARS + 1);
        let text = [
            entry("first"),
            entry("second\nline two"),
            entry(" first "),
            entry(&long),
            entry(""),
        ]
        .concat();
        assert_eq!(parse_history(&text), vec!["first".to_owned(), "second\nline two".to_owned()]);
    }

    #[test]
    fn history_keeps_the_newest_duplicate_and_bounds_the_count() {
        let mut text = String::new();
        for index in 0..(MAX_ENTRIES + 5) {
            text.push_str(&entry(&format!("prompt {index}")));
        }
        text.push_str(&entry("prompt 0"));
        let entries = parse_history(&text);
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries[0], "prompt 0", "the newest duplicate is kept");
        assert_eq!(entries[MAX_ENTRIES - 1], "prompt 6");
    }

    #[test]
    fn an_entry_at_the_size_limit_is_kept() {
        let at_limit = "y".repeat(MAX_ENTRY_CHARS);
        let text = [entry(&at_limit), entry(&"z".repeat(MAX_ENTRY_CHARS + 1))].concat();
        assert_eq!(parse_history(&text), vec![at_limit]);
    }

    #[test]
    fn history_parses_crlf_and_ignores_malformed_lines() {
        let text = "# 2026-01-01 00:00:00.000000\r\n+one\r\nnot a history line\r\n+two\r\n\r\n";
        assert_eq!(parse_history(text), vec!["one\ntwo".to_owned()]);
        assert!(parse_history("").is_empty());
    }

    #[test]
    fn a_repeated_newest_prompt_is_not_stored_again() {
        let text = entry("deploy staging");
        assert_eq!(history_record(&text, "deploy staging"), None);
        let record = history_record(&text, "deploy production").unwrap();
        assert!(record.ends_with("+deploy production\n\n"));
        assert!(record.starts_with("# "));
        // A multi-line prompt stores one `+` line per line.
        let record = history_record("", "first\nsecond").unwrap();
        assert!(record.contains("+first\n+second\n\n"));
    }

    #[test]
    fn a_file_without_a_final_newline_is_not_corrupted() {
        let record = history_record("# 2026-01-01 00:00:00.000000\n+old", "new").unwrap();
        assert!(record.starts_with('\n'));
        assert!(record.contains("+new"));
        // A complete entry and an empty file already separate the next record.
        assert!(!history_record(&entry("old"), "new").unwrap().starts_with('\n'));
        assert!(!history_record("", "new").unwrap().starts_with('\n'));
        assert_eq!(history_record("", ""), None);
    }

    #[test]
    fn only_an_operator_owns_the_cross_chat_history() {
        let actors = [
            (EffectActor::operator(None), true),
            (EffectActor::operator(Some("issuer/owner".into())), true),
            (EffectActor::Member { account: "issuer/member".into() }, false),
            (EffectActor::Peer { actor: "issuer/agent".into() }, false),
            (EffectActor::Scoped { actor: "limited".into() }, false),
            (EffectActor::producer("scheduled"), false),
        ];
        for (actor, expected) in actors {
            assert_eq!(owner_only(&actor), expected, "{actor:?}");
        }
    }

    #[test]
    fn appending_reads_back_through_the_cli_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE);
        assert!(append_entry(&path, "first").unwrap());
        assert!(append_entry(&path, "second\nline").unwrap());
        assert!(!append_entry(&path, "second\nline").unwrap(), "repeat of newest");
        assert!(append_entry(&path, "first").unwrap(), "only the newest is compared");
        assert_eq!(read_entries(&path).unwrap(), vec!["first", "second\nline"]);
        assert!(append_entry(&path, "   ").is_ok_and(|stored| !stored));
        let missing = dir.path().join("missing");
        assert!(read_entries(&missing).unwrap().is_empty());
    }
}
