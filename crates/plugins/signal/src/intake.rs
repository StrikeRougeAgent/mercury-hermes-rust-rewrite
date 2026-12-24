//! Signal envelope intake: turn signal-cli receive-stream envelopes into canonical intake events
//! for direct chats, Note to Self and groups, and commit each logical input exactly once across
//! disconnects via a persisted checkpoint.
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use uuid::Uuid;

/// The message a reply points back at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalQuote {
    pub author: String,
    pub timestamp: i64,
    pub text: Option<String>,
}

/// An attachment's daemon-side identity; the bytes stay with the daemon until fetched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalAttachment {
    pub id: String,
    pub content_type: Option<String>,
    pub filename: Option<String>,
    pub size: Option<u64>,
}

/// Which conversation an envelope belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignalRoute {
    Direct { peer: String },
    NoteToSelf,
    Group { group_id: String },
}
impl SignalRoute {
    fn key(&self) -> String {
        match self {
            Self::Direct { peer } => format!("direct:{peer}"),
            Self::NoteToSelf => "self".into(),
            Self::Group { group_id } => format!("group:{group_id}"),
        }
    }
}

/// One committed unit of inbound Signal traffic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignalIntakeEvent {
    /// Deterministic identity from `(route, sender, timestamp)` — replays of the same envelope
    /// produce the same id, so the checkpoint can drop them.
    pub event_id: String,
    pub route: SignalRoute,
    /// Canonical sender: `aci:<uuid>` when the envelope carries a valid ACI, else the number.
    pub sender: String,
    pub timestamp: i64,
    pub text: Option<String>,
    pub quote: Option<SignalQuote>,
    pub attachments: Vec<SignalAttachment>,
}
impl SignalIntakeEvent {
    fn new(
        route: SignalRoute,
        sender: String,
        timestamp: i64,
        text: Option<String>,
        quote: Option<SignalQuote>,
        attachments: Vec<SignalAttachment>,
    ) -> Self {
        let event_id = format!("{}:{sender}:{timestamp}", route.key());
        Self { event_id, route, sender, timestamp, text, quote, attachments }
    }
}

/// The source number field: newer signal-cli writes `sourceNumber`, older builds `source`.
fn number_of(envelope: &Value) -> &Value {
    envelope
        .get("sourceNumber")
        .or_else(|| envelope.get("source"))
        .unwrap_or(&Value::Null)
}

/// `aci:<uuid>` when the uuid field parses to a non-nil UUID, else the number field.
fn canonical(uuid_field: &Value, number_field: &Value) -> Option<String> {
    if let Some(id) = uuid_field.as_str().and_then(|raw| Uuid::parse_str(raw).ok())
        && !id.is_nil()
    {
        return Some(format!("aci:{id}"));
    }
    number_field.as_str().map(str::to_owned)
}

/// Whether the envelope's source or a sent message's destination names the local account,
/// accepting either its ACI or its number form.
fn is_local(field_uuid: &Value, field_number: &Value, local_account: &str) -> bool {
    field_number.as_str() == Some(local_account)
        || field_uuid
            .as_str()
            .and_then(|raw| Uuid::parse_str(raw).ok())
            .is_some_and(|id| format!("aci:{id}") == local_account)
}

fn parse_quote(message: &Value) -> Option<SignalQuote> {
    let quote = message.get("quote")?;
    let timestamp = quote["id"].as_i64()?;
    let author = canonical(&quote["authorUuid"], &quote["author"])?;
    Some(SignalQuote {
        author,
        timestamp,
        text: quote["text"].as_str().map(str::to_owned),
    })
}

fn parse_attachments(message: &Value) -> Vec<SignalAttachment> {
    message["attachments"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(SignalAttachment {
                        id: item["id"].as_str()?.to_owned(),
                        content_type: item["contentType"].as_str().map(str::to_owned),
                        filename: item["filename"].as_str().map(str::to_owned),
                        size: item["size"].as_u64(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Classify one receive-stream envelope. Returns `None` for anything that is not inbound input:
/// receipts, typing indicators, our own outbound echoes (known or foreign-destination sync
/// frames) and malformed frames.
///
/// `outbound_echo_timestamps` holds the sent timestamps Mercury itself submitted: a Note to Self
/// frame carrying one of them is our own echo, not new input.
pub fn parse_envelope(
    local_account: &str,
    outbound_echo_timestamps: &HashSet<i64>,
    envelope: &Value,
) -> Option<SignalIntakeEvent> {
    let envelope = envelope.get("envelope").unwrap_or(envelope);
    let sender = canonical(&envelope["sourceUuid"], number_of(envelope))?;
    let data = envelope.get("dataMessage").filter(|message| message.is_object());
    let sync_sent = envelope
        .get("syncMessage")
        .and_then(|sync| sync.get("sentMessage"))
        .filter(|message| message.is_object());
    let (route, message, timestamp) = if let Some(message) = data {
        // A live data message: direct unless it carries a group.
        let timestamp = envelope["timestamp"].as_i64()?;
        let route = message["groupInfo"]["groupId"]
            .as_str()
            .map(|group_id| SignalRoute::Group {
                group_id: group_id.to_owned(),
            })
            .unwrap_or(SignalRoute::Direct {
                peer: sender.clone(),
            });
        (route, message, timestamp)
    } else if let Some(sent) = sync_sent {
        // A synced sent frame is Note to Self only when we sent it to ourselves, outside any
        // group — and not a Mercury outbound echo.
        let is_self = is_local(&envelope["sourceUuid"], number_of(envelope), local_account)
            && is_local(&sent["destinationUuid"], &sent["destination"], local_account)
            && !sent.get("groupInfo").is_some_and(Value::is_object);
        let timestamp = sent["timestamp"].as_i64()?;
        if !is_self || outbound_echo_timestamps.contains(&timestamp) {
            return None;
        }
        (SignalRoute::NoteToSelf, sent, timestamp)
    } else {
        return None;
    };
    Some(SignalIntakeEvent::new(
        route,
        sender,
        timestamp,
        message["message"].as_str().map(str::to_owned),
        parse_quote(message),
        parse_attachments(message),
    ))
}

/// The intake commit log: which event ids already produced a turn, and the newest committed
/// timestamp. Persisted so a reconnect or restart cannot double-commit a replayed envelope.
#[derive(Clone, Debug, Default)]
pub struct IntakeCheckpoint {
    pub checkpoint_ts: i64,
    pub committed: BTreeSet<String>,
}
impl IntakeCheckpoint {
    /// Commit a new event exactly once. Already-committed ids — replayed envelopes from before or
    /// after the checkpoint — are dropped. The checkpoint advances to the newest committed input.
    pub fn accept(&mut self, event: SignalIntakeEvent) -> Option<SignalIntakeEvent> {
        if !self.committed.insert(event.event_id.clone()) {
            return None;
        }
        self.checkpoint_ts = self.checkpoint_ts.max(event.timestamp);
        Some(event)
    }

    /// Persist the commit log (caller picks the conversation-scoped path).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&json!({
                "checkpoint_ts": self.checkpoint_ts,
                "committed": self.committed.iter().collect::<Vec<_>>(),
            }))
            .map_err(std::io::Error::other)?,
        )
    }

    /// Reload the commit log after a restart or reconnect. A missing file starts empty.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error),
        };
        let saved: Value = serde_json::from_str(&text).map_err(std::io::Error::other)?;
        let checkpoint_ts = saved["checkpoint_ts"].as_i64().unwrap_or(0);
        let committed = saved["committed"]
            .as_array()
            .map(|ids| ids.iter().filter_map(|id| id.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        Ok(Self { checkpoint_ts, committed })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOCAL: &str = "+15551234567";
    const LOCAL_ACI: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const PEER_ACI: &str = "01234567-89ab-4def-8123-0123456789ab";

    fn empty_echoes() -> HashSet<i64> {
        HashSet::new()
    }

    /// Acceptance 1: a direct message keeps its sender, quote and conversation identity.
    #[test]
    fn a_direct_message_keeps_sender_quote_and_identity() {
        let event = parse_envelope(
            LOCAL,
            &empty_echoes(),
            &json!({"envelope":{
                "sourceUuid":PEER_ACI,"sourceNumber":"+19998887777",
                "timestamp":1800000000000i64,
                "dataMessage":{"timestamp":1800000000000i64,"message":"back soon",
                    "quote":{"id":1799999999999i64,"author":"+19998887777",
                        "authorUuid":PEER_ACI,"text":"where are you?"}}
            }}),
        )
        .unwrap();
        assert_eq!(event.sender, format!("aci:{PEER_ACI}"));
        assert_eq!(event.route, SignalRoute::Direct { peer: format!("aci:{PEER_ACI}") });
        assert_eq!(event.text.as_deref(), Some("back soon"));
        assert_eq!(
            event.quote,
            Some(SignalQuote {
                author: format!("aci:{PEER_ACI}"),
                timestamp: 1799999999999,
                text: Some("where are you?".into()),
            })
        );
        assert!(event.attachments.is_empty());
        // Identity is deterministic: parsing the same envelope again yields the same id.
        assert_eq!(
            event.event_id,
            format!("direct:aci:{PEER_ACI}:aci:{PEER_ACI}:1800000000000")
        );
    }

    /// Acceptance 1: Note to Self arrives via the sync channel — and a Mercury outbound echo on
    /// the same timestamp is suppressed.
    #[test]
    fn note_to_self_is_routed_and_mercury_echoes_are_dropped() {
        let sync = |timestamp: i64| {
            json!({"envelope":{
                "sourceUuid":LOCAL_ACI,"sourceNumber":LOCAL,
                "timestamp":timestamp,
                "syncMessage":{"sentMessage":{"timestamp":timestamp,"destination":LOCAL,
                    "destinationUuid":LOCAL_ACI,"message":"reminder"}}
            }})
        };
        let event = parse_envelope(LOCAL, &empty_echoes(), &sync(1800000000001)).unwrap();
        assert_eq!(event.route, SignalRoute::NoteToSelf);
        assert_eq!(event.sender, format!("aci:{LOCAL_ACI}"));
        assert_eq!(event.timestamp, 1800000000001);
        assert_eq!(event.event_id, format!("self:aci:{LOCAL_ACI}:1800000000001"));
        // The same frame replaying a timestamp Mercury sent is an echo, not input.
        let echoes: HashSet<i64> = [1800000000001].into_iter().collect();
        assert_eq!(parse_envelope(LOCAL, &echoes, &sync(1800000000001)), None);
    }

    /// Acceptance 1: a group message keeps its group, sender and attachment identities.
    #[test]
    fn a_group_message_keeps_sender_and_attachment_identity() {
        let event = parse_envelope(
            LOCAL,
            &empty_echoes(),
            &json!({"envelope":{
                "sourceUuid":PEER_ACI,"sourceNumber":"+19998887777",
                "timestamp":1800000000002i64,
                "dataMessage":{"timestamp":1800000000002i64,"message":"photos",
                    "groupInfo":{"groupId":"Z3JvdXA=","type":"DELIVER"},
                    "attachments":[
                        {"id":"att-1","contentType":"image/png","filename":"a.png","size":1024},
                        {"id":"att-2","contentType":"application/pdf","size":4096}]}
            }}),
        )
        .unwrap();
        assert_eq!(event.route, SignalRoute::Group { group_id: "Z3JvdXA=".into() });
        assert_eq!(event.sender, format!("aci:{PEER_ACI}"));
        assert_eq!(
            event.attachments,
            [
                SignalAttachment {
                    id: "att-1".into(),
                    content_type: Some("image/png".into()),
                    filename: Some("a.png".into()),
                    size: Some(1024),
                },
                SignalAttachment {
                    id: "att-2".into(),
                    content_type: Some("application/pdf".into()),
                    filename: None,
                    size: Some(4096),
                },
            ]
        );
        assert_eq!(event.event_id, format!("group:Z3JvdXA=:aci:{PEER_ACI}:1800000000002"));
    }

    /// Acceptance 2: replay before and after the persisted checkpoint commits each input once.
    #[test]
    fn replays_across_a_reconnect_commit_each_event_exactly_once() {
        let echoes = empty_echoes();
        let direct = |timestamp: i64| {
            parse_envelope(
                LOCAL,
                &echoes,
                &json!({"envelope":{"sourceUuid":PEER_ACI,"timestamp":timestamp,
                    "dataMessage":{"message":format!("m{timestamp}")}}}),
            )
            .unwrap()
        };
        let dir = std::env::temp_dir().join(format!("mercury-signal-intake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("intake.json");
        let mut checkpoint = IntakeCheckpoint::default();
        assert!(checkpoint.accept(direct(100)).is_some());
        assert!(checkpoint.accept(direct(200)).is_some());
        // The stream drops before the daemon's backlog replay. Save, reload, replay.
        checkpoint.save(&path).unwrap();
        let mut restored = IntakeCheckpoint::load(&path).unwrap();
        assert_eq!(restored.checkpoint_ts, 200);
        // Before-checkpoint replays and after-checkpoint arrivals each commit exactly once.
        assert!(restored.accept(direct(100)).is_none(), "replayed event must not re-commit");
        assert!(restored.accept(direct(200)).is_none());
        let fresh = restored.accept(direct(300)).unwrap();
        assert_eq!(fresh.event_id, restored.committed.iter().last().unwrap().clone());
        assert!(restored.accept(direct(300)).is_none(), "a replayed new event is also dropped");
        assert_eq!(restored.committed.len(), 3);
        assert_eq!(restored.checkpoint_ts, 300);
        // A second reload keeps the same memory.
        let reloaded = IntakeCheckpoint::load(&path).unwrap();
        assert_eq!(reloaded.committed, checkpoint.committed);
        assert!(IntakeCheckpoint::load(&dir.join("missing.json")).unwrap().committed.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Acceptance 3: ambiguous, empty and non-Note-to-Self sync frames are ignored cleanly.
    #[test]
    fn ambiguous_and_non_input_frames_are_ignored() {
        let echoes = empty_echoes();
        // A synced send to a group or to another person is our own outbound echo, not input.
        for sent in [
            json!({"timestamp":10,"destination":"+19998887777","message":"out"}),
            json!({"timestamp":10,"destination":LOCAL,"destinationUuid":LOCAL_ACI,
                "groupInfo":{"groupId":"Z3JvdXA="},"message":"out"}),
        ] {
            let envelope = json!({"envelope":{"sourceUuid":LOCAL_ACI,"sourceNumber":LOCAL,
                "timestamp":10,"syncMessage":{"sentMessage":sent}}});
            assert_eq!(parse_envelope(LOCAL, &echoes, &envelope), None);
        }
        // Receipts and empty or identity-less envelopes carry no intake.
        for envelope in [
            json!({"envelope":{"sourceUuid":PEER_ACI,"timestamp":1,"receiptMessage":{"when":1}}}),
            json!({"envelope":{"sourceUuid":PEER_ACI,"timestamp":1}}),
            json!({"envelope":{"timestamp":1,"dataMessage":{"message":"no sender"}}}),
            json!({"envelope":{"sourceUuid":"not-a-uuid","timestamp":1,"dataMessage":{"message":"?"}}}),
            json!({"envelope":{"sourceUuid":"00000000-0000-0000-0000-000000000000",
                "timestamp":1,"dataMessage":{"message":"nil uuid"}}}),
            json!({}),
            json!({"envelope":{"sourceNumber":"+19998887777",
                "dataMessage":{"message":"no timestamp"}}}),
        ] {
            assert_eq!(parse_envelope(LOCAL, &echoes, &envelope), None, "{envelope}");
        }
        // A number-only sender still resolves, as a number — not an ACI.
        let event = parse_envelope(
            LOCAL,
            &echoes,
            &json!({"envelope":{"sourceNumber":"+19998887777","timestamp":9,
                "dataMessage":{"message":"hi"}}}),
        )
        .unwrap();
        assert_eq!(event.sender, "+19998887777");
        assert_eq!(event.route, SignalRoute::Direct { peer: "+19998887777".into() });
    }
}
