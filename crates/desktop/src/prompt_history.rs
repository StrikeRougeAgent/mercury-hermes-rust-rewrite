//! Composer suggestions from the profile's shared prompt history.
//!
//! The gateway owns the history file (`<profile home>/.hermes_history`, the one the classic CLI
//! and the TUI complete from) and answers `prompt.history.list` / `prompt.history.add` to the
//! machine owner only. This module keeps the client side: the entries last read, the suggestion
//! for the current draft, and the draft a dismissal belongs to. A suggestion only ever edits the
//! draft; sending stays the user's own Enter.
use serde_json::Value;

pub(super) const MAX_ENTRIES: usize = 1000;

#[derive(Default)]
pub(super) struct State {
    entries: Vec<String>,
    /// The route and session the entries were loaded for; a different one reloads.
    key: Option<String>,
    suggestion: Option<String>,
    /// The draft a dismissal belongs to. Typing past it offers suggestions again.
    dismissed: Option<String>,
}

impl State {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Whether this route needs its history read (never loaded, or another profile/chat).
    pub(super) fn wants(&self, key: &str) -> bool {
        self.key.as_deref() != Some(key)
    }

    /// Start a read for `key`: never offer another chat's entries while it is in flight.
    pub(super) fn begin(&mut self, key: String) {
        *self = Self { key: Some(key), ..Self::default() };
    }

    pub(super) fn suffix(&self) -> Option<&str> {
        self.suggestion.as_deref()
    }

    /// Hide the suggestion without dismissing it for the draft (the caret left the end).
    pub(super) fn hide(&mut self) {
        self.suggestion = None;
    }

    /// Take a `prompt.history.list` answer. An error (an unsupported gateway, or a route that is
    /// not the owner) leaves no entries rather than an error banner: suggestions are optional.
    pub(super) fn loaded(&mut self, key: String, result: Result<Value, String>, draft: &str, enabled: bool) {
        // A reply for a route the window has left must not repopulate another profile's entries.
        if self.key.is_some() && self.key.as_deref() != Some(key.as_str()) {
            return;
        }
        self.key = Some(key);
        self.entries = result
            .ok()
            .and_then(|reply| reply["entries"].as_array().cloned())
            .map(|entries| entries.iter().filter_map(|entry| entry.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        self.refresh(draft, enabled);
    }

    /// Keep a prompt that was just sent, so it suggests before the file read catches up.
    pub(super) fn remember(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if self.entries.first().is_some_and(|newest| newest == text) {
            return;
        }
        self.entries.retain(|entry| entry != text);
        self.entries.insert(0, text.to_owned());
        self.entries.truncate(MAX_ENTRIES);
    }

    /// Recompute the suggestion for the draft. A disabled setting or a dismissed draft shows none.
    pub(super) fn refresh(&mut self, draft: &str, enabled: bool) {
        let dismissed = self.dismissed.as_deref() == Some(draft);
        self.suggestion = if enabled && !dismissed { suggest(draft, &self.entries) } else { None };
    }

    /// The suffix to insert for this draft, if one is showing. Accepting clears the dismissal.
    pub(super) fn accept(&mut self, draft: &str, enabled: bool) -> Option<String> {
        self.refresh(draft, enabled);
        let suffix = self.suggestion.take()?;
        self.dismissed = None;
        Some(suffix)
    }

    /// Hide the suggestion until the draft changes.
    pub(super) fn dismiss(&mut self, draft: &str) {
        self.dismissed = Some(draft.to_owned());
        self.suggestion = None;
    }
}

/// The rest of the newest matching entry after the draft's last line, or `None`.
///
/// Same rule as the CLI's history auto-suggest: the draft's last line is matched against every
/// line of every past prompt, newest first. A line that already equals the entry line exactly
/// continues with the entry's following lines; an entry with nothing left falls through to the
/// next one.
pub(super) fn suggest(draft: &str, entries: &[String]) -> Option<String> {
    let line = draft.rsplit('\n').next().unwrap_or(draft);
    if line.trim().is_empty() {
        return None;
    }
    for entry in entries {
        let lines: Vec<&str> = entry.split('\n').collect();
        for (index, stored) in lines.iter().enumerate() {
            let Some(rest) = stored.strip_prefix(line) else { continue };
            let following = &lines[index + 1..];
            if rest.is_empty() && following.is_empty() {
                continue;
            }
            let mut suffix = String::from(rest);
            for next in following {
                suffix.push('\n');
                suffix.push_str(next);
            }
            return Some(suffix);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entries(list: &[&str]) -> Vec<String> {
        list.iter().map(|entry| (*entry).to_owned()).collect()
    }

    #[test]
    fn the_drafts_last_line_completes_from_the_newest_matching_entry() {
        let history = entries(&["deploy staging", "fix the tests", "fix the flaky tests"]);
        assert_eq!(suggest("fix the t", &history), Some("ests".into()));
        assert_eq!(suggest("deploy ", &history), Some("staging".into()));
        assert_eq!(suggest("nothing like this", &history), None);
        assert_eq!(suggest("", &history), None);
        assert_eq!(suggest("   ", &history), None);
        assert_eq!(suggest("Fix the t", &history), None, "matching is case-sensitive");
    }

    #[test]
    fn a_multi_line_prompt_continues_after_its_matched_line() {
        let history = entries(&["first line\nsecond line\nthird"]);
        assert_eq!(suggest("second l", &history), Some("ine\nthird".into()));
        assert_eq!(suggest("first line\nsec", &history), Some("ond line\nthird".into()));
    }

    #[test]
    fn an_exact_entry_with_nothing_left_falls_through_to_an_older_one() {
        let history = entries(&["fix the tests", "fix the tests first"]);
        assert_eq!(suggest("fix the tests", &history), Some(" first".into()));
        let history = entries(&["fix the tests"]);
        assert_eq!(suggest("fix the tests", &history), None);
        // An exact middle line continues with the lines after it.
        let history = entries(&["first line\nsecond line\nthird"]);
        assert_eq!(suggest("first line", &history), Some("\nsecond line\nthird".into()));
    }

    #[test]
    fn a_dismissal_lasts_until_the_draft_changes() {
        let mut state = State::default();
        state.loaded("route".into(), Ok(json!({"entries":["ship the desktop build"]})), "ship", true);
        state.refresh("ship the d", true);
        assert_eq!(state.suggestion.as_deref(), Some("esktop build"));
        state.dismiss("ship the d");
        state.refresh("ship the d", true);
        assert_eq!(state.suggestion, None);
        state.refresh("ship the de", true);
        assert_eq!(state.suggestion.as_deref(), Some("sktop build"));
    }

    #[test]
    fn accepting_returns_the_suffix_and_never_the_draft() {
        let mut state = State::default();
        state.loaded("route".into(), Ok(json!({"entries":["ship the desktop build"]})), "", true);
        assert_eq!(state.accept("ship the d", true), Some("esktop build".into()));
        assert_eq!(state.accept("ship the d", true), Some("esktop build".into()), "recomputed per call");
        assert_eq!(state.accept("ship the d", false), None, "a disabled setting offers nothing");
        // Accepting clears an older dismissal, so the same draft suggests again later.
        state.dismiss("ship");
        assert_eq!(state.accept("ship the d", true), Some("esktop build".into()));
        state.refresh("ship", true);
        assert_eq!(state.suffix(), Some(" the desktop build"));
    }

    #[test]
    fn a_new_route_starts_empty_and_hiding_keeps_the_draft() {
        let mut state = State::default();
        state.loaded("route".into(), Ok(json!({"entries":["ship the desktop build"]})), "ship", true);
        assert_eq!(state.suffix(), Some(" the desktop build"));
        state.hide();
        assert_eq!(state.suffix(), None);
        state.begin("other".into());
        assert!(state.entries.is_empty());
        assert!(!state.wants("other"));
        assert!(state.wants("route"));
        // The read in flight for `other` still applies; a late reply for `route` does not.
        state.loaded("other".into(), Ok(json!({"entries":["other prompt"]})), "o", true);
        assert_eq!(state.entries, entries(&["other prompt"]));
        state.loaded("route".into(), Ok(json!({"entries":["stale prompt"]})), "s", true);
        assert_eq!(state.entries, entries(&["other prompt"]));
    }

    #[test]
    fn a_remembered_prompt_leads_and_is_never_duplicated() {
        let mut state = State::default();
        state.loaded("route".into(), Ok(json!({"entries":["a","b","c"]})), "", true);
        state.remember("b");
        assert_eq!(state.entries, entries(&["b", "a", "c"]));
        state.remember("b");
        assert_eq!(state.entries, entries(&["b", "a", "c"]));
        state.remember("  ");
        assert_eq!(state.entries.len(), 3);
    }

    #[test]
    fn a_failed_or_malformed_read_offers_nothing() {
        let mut state = State::default();
        state.loaded("route".into(), Err("permission denied".into()), "ship", true);
        assert_eq!(state.suggestion, None);
        assert!(!state.wants("route"));
        state.begin("other".into());
        state.loaded("other".into(), Ok(json!({"entries":[1,"ok"]})), "o", true);
        assert_eq!(state.entries, entries(&["ok"]));
        assert_eq!(state.suggestion.as_deref(), Some("k"));
    }

    #[test]
    fn accepting_a_suggestion_edits_the_draft_and_never_sends() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = crate::Mercury::new();
            app.profile_settings.saved.prompt_history_suggestions = true;
            app.prompt_history.loaded("route".into(), Ok(json!({"entries":["ship the desktop build"]})), "", true);
            app.composer = iced::widget::text_editor::Content::with_text("ship the d");
            app.composer.perform(iced::widget::text_editor::Action::Move(iced::widget::text_editor::Motion::DocumentEnd));
            let _ = app.update(crate::Message::PromptHistoryAccept);
            assert_eq!(app.composer.text(), "ship the desktop build");
            assert!(!app.chat.submitting);
            assert!(app.composer_at_end());
            app.composer = iced::widget::text_editor::Content::with_text("a\nb");
            app.composer.perform(iced::widget::text_editor::Action::Move(iced::widget::text_editor::Motion::DocumentEnd));
            assert!(app.composer_at_end(), "the end of a multi-line draft");
            app.composer.perform(iced::widget::text_editor::Action::SelectAll);
            assert!(!app.composer_at_end(), "a selection is not a caret");
            app.composer.perform(iced::widget::text_editor::Action::Move(iced::widget::text_editor::Motion::DocumentEnd));
            app.composer.perform(iced::widget::text_editor::Action::Move(iced::widget::text_editor::Motion::Left));
            assert!(!app.composer_at_end(), "the caret left the end");
            let typed = app.composer.text();
            let _ = app.update(crate::Message::PromptHistoryAccept);
            assert_eq!(app.composer.text(), typed, "no suggestion is taken from the middle");
        });
    }
}
