//! Holding a silence-eligible turn's reply text until its silence verdict is known.
//!
//! A routine may answer with a bare marker (`[SILENT]` and its formatted or damaged
//! variants) to mean "nothing to report". The durable transcript keeps that answer for
//! the model and the audit trail, but a local viewer must never see it - not as
//! streamed text, not as a placeholder, and not replayed after a reconnect. This hold
//! sits in front of the viewer only: the engine has already stored every chunk.
//!
//! Interactive turns never hold. A steer closes the held reply: a real answer is
//! published once (the client would otherwise lose it, since it never streamed), and
//! an intentional marker stays quiet.

use mercury_engine::cron::is_quiet_reply;

#[derive(Default)]
pub(super) struct ReplyHold {
    /// Reply text produced but not published yet.
    text: String,
    /// Set for a silence-eligible (automation) turn.
    eligible: bool,
    /// Set once the held reply was settled; later text streams directly.
    released: bool,
    /// Set when a human steer turned the rest of the turn into interactive delivery.
    steered: bool,
}

impl ReplyHold {
    pub(super) fn for_turn(eligible: bool) -> Self {
        Self { eligible, ..Self::default() }
    }

    /// Whether reply text is currently withheld from viewers.
    pub(super) fn holding(&self) -> bool {
        self.eligible && !self.released
    }

    /// Whether a human steer made the rest of this turn interactive.
    pub(super) fn steered(&self) -> bool {
        self.steered
    }

    /// A streamed chunk: returns the text to publish now, or `None` while it is held.
    pub(super) fn chunk(&mut self, text: &str) -> Option<String> {
        if !self.holding() {
            return Some(text.to_owned());
        }
        self.text.push_str(text);
        None
    }

    /// The stored reply supersedes the chunks seen so far (a snapshot carries the
    /// authoritative text, including replies a non-streaming provider never chunked).
    pub(super) fn reconcile(&mut self, reply: &str) {
        if self.holding() {
            self.text = reply.to_owned();
        }
    }

    /// A tool call ended the reply before the turn did: publish real narration now and
    /// keep holding the next reply. A marker before a tool call is not a final answer.
    pub(super) fn before_tool(&mut self) -> Option<String> {
        if !self.holding() {
            return None;
        }
        let text = std::mem::take(&mut self.text);
        (!text.trim().is_empty() && !is_quiet_reply(&text)).then_some(text)
    }

    /// A steer closes the reply. Publish it unless it was an intentional silence, and
    /// treat what follows as an interactive reply that streams normally.
    pub(super) fn boundary(&mut self) -> Option<String> {
        if !self.holding() {
            return None;
        }
        self.released = true;
        self.steered = true;
        let text = std::mem::take(&mut self.text);
        (!text.trim().is_empty() && !is_quiet_reply(&text)).then_some(text)
    }

    /// The turn ended: publish the final reply once, unless it was silence.
    pub(super) fn finish(&mut self) -> Option<String> {
        if !self.holding() {
            return None;
        }
        self.released = true;
        let text = std::mem::take(&mut self.text);
        (!text.trim().is_empty() && !is_quiet_reply(&text)).then_some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::ReplyHold;

    fn held(chunks: &[&str]) -> ReplyHold {
        let mut hold = ReplyHold::for_turn(true);
        for chunk in chunks {
            assert_eq!(hold.chunk(chunk), None, "{chunk:?} was published early");
        }
        hold
    }

    #[test]
    fn an_interactive_turn_streams_every_chunk() {
        let mut hold = ReplyHold::for_turn(false);
        for chunk in ["A streamed ", "reply."] {
            assert_eq!(hold.chunk(chunk).as_deref(), Some(chunk));
        }
        assert!(!hold.holding());
    }

    #[test]
    fn a_marker_split_across_chunks_stays_held_and_settles_quiet() {
        for chunks in [
            &["[SI", "LENT]"][..],
            &["`[", "\u{200b}SIL", "ENT]`"][..],
            &["```text\n[SI", "LENT]\n```"][..],
            &["[S", "LENT", "]"][..],
        ] {
            let mut hold = held(chunks);
            assert_eq!(hold.finish(), None, "{chunks:?}");
        }
    }

    #[test]
    fn a_real_answer_is_published_once_at_the_end() {
        let chunks = ["A streamed ", "reply."];
        let mut hold = held(&chunks);
        assert_eq!(hold.finish().as_deref(), Some("A streamed reply."));
    }

    #[test]
    fn prose_that_mentions_the_marker_is_not_silence() {
        let text = "Example [SILENT] is how a routine stays quiet.";
        let mut hold = held(&[text]);
        assert_eq!(hold.finish().as_deref(), Some(text));
    }

    #[test]
    fn a_multiline_code_example_is_not_silence() {
        let text = "```text\n[SILENT]\nReport content\n```";
        let mut hold = held(&[text]);
        assert_eq!(hold.finish().as_deref(), Some(text));
    }

    #[test]
    fn a_steer_publishes_a_held_answer_once_and_releases_the_rest() {
        let mut hold = held(&["A streamed ", "reply."]);
        assert_eq!(hold.boundary().as_deref(), Some("A streamed reply."));
        assert_eq!(hold.chunk("Next human reply.").as_deref(), Some("Next human reply."));
        assert_eq!(hold.finish(), None, "the released text is not sent twice");
    }

    #[test]
    fn a_steer_after_a_marker_keeps_it_quiet() {
        let mut hold = held(&["[SIL", "ENT]"]);
        assert!(!hold.steered());
        assert_eq!(hold.boundary(), None);
        assert!(hold.steered(), "the rest of the turn is interactive");
        // A human asking for the literal marker gets it.
        assert_eq!(hold.chunk("[SILENT]").as_deref(), Some("[SILENT]"));
    }

    #[test]
    fn a_settled_hold_ignores_later_chunks_and_reconciliation() {
        let mut hold = held(&["[SILENT]"]);
        assert_eq!(hold.boundary(), None);
        hold.reconcile("late text");
        assert_eq!(hold.finish(), None, "the hold is settled");
    }

    #[test]
    fn a_boundary_with_no_reply_publishes_nothing() {
        let mut hold = ReplyHold::for_turn(true);
        assert_eq!(hold.boundary(), None);
        assert_eq!(hold.boundary(), None, "a released hold has no boundary");
    }

    #[test]
    fn a_snapshot_reconciles_text_the_stream_missed() {
        let mut hold = held(&["First fragment."]);
        hold.reconcile("First fragment. Second fragment.");
        assert_eq!(hold.finish().as_deref(), Some("First fragment. Second fragment."));
    }

    #[test]
    fn a_tool_call_publishes_narration_and_keeps_holding_the_next_reply() {
        let mut hold = held(&["Checking the fixture."]);
        assert_eq!(hold.before_tool().as_deref(), Some("Checking the fixture."));
        assert!(hold.holding(), "the next reply is still held");
        assert_eq!(hold.chunk("[SILENT]"), None);
        assert_eq!(hold.finish(), None);

        let mut marker = held(&["[SILENT]"]);
        assert_eq!(marker.before_tool(), None, "a marker before a tool call is not narration");
    }
}
