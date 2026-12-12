use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};

/// A server-issued, attenuated grant for existing sessions in one profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionGrant {
    pub actor: String,
    pub sessions: BTreeSet<String>,
    pub operations: BTreeSet<SessionOperation>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOperation { Discover, Read, Submit, Control }

impl SessionGrant {
    /// Bound the grant and reject malformed identifiers before checking existence.
    pub(super) fn validate(&self) -> anyhow::Result<()> {
        fn valid(s: &str) -> bool {
            !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
        }
        anyhow::ensure!(valid(&self.actor) && !self.sessions.is_empty() && self.sessions.len() <= 256
            && self.sessions.iter().all(|id| valid(id)) && !self.operations.is_empty(), "invalid session grant");
        Ok(())
    }
}

/// Who stands behind one effect. A client never claims this: the gateway reads it
/// from the credential that admitted the work and records it with the admission.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum EffectActor {
    /// A local operator, optionally the verified account that signed in.
    Operator { #[serde(default, skip_serializing_if = "Option::is_none")] account: Option<String> },
    /// A governed member of this profile's shared workspace.
    Member { account: String },
    /// A delegated peer request, bound by its route grant.
    Peer { actor: String },
    /// A client holding a scoped session grant. It settles only the work that
    /// grant admitted, never an operator's, a member's or a producer's turn.
    Scoped { actor: String },
    /// Work the gateway started itself: a schedule, a channel or an unattended job.
    Producer { class: String },
}

impl EffectActor {
    pub(crate) fn operator(account: Option<String>) -> Self {
        Self::Operator { account }
    }

    pub(crate) fn producer(kind: &str) -> Self {
        Self::Producer { class: kind.into() }
    }

    /// The stable account string of a verified sign-in, or of a member turn.
    pub(crate) fn account(identity: &crate::auth::mercury::VerifiedIdentity) -> String {
        format!("{}/{}", identity.issuer, identity.subject)
    }

    fn is_operator(&self) -> bool {
        matches!(self, Self::Operator { .. })
    }
}

/// The identity carried from admission to the operation that performs the effect:
/// profile, session, workspace, actor and the execution generation it belongs to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct EffectIdentity {
    pub(crate) profile: String,
    pub(crate) session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) workspace: Option<String>,
    pub(crate) actor: EffectActor,
    pub(crate) execution_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) route_generation: Option<u64>,
}

/// A settlement refusal. The reason names the rule; the message is what the
/// refusing client is told, and neither repeats an account, a path or a key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Refusal {
    StaleGeneration,
    OtherActor,
    OtherProfile,
    ReadOnly,
}

impl Refusal {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::StaleGeneration => "stale_generation",
            Self::OtherActor => "approval_owned_by_another_actor",
            Self::OtherProfile => "unsupported_profile",
            Self::ReadOnly => "permission_denied",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::StaleGeneration => "This approval belongs to an older turn",
            Self::OtherActor => "This approval was requested by another actor",
            Self::OtherProfile => "This approval belongs to another profile or session",
            Self::ReadOnly => "This client cannot settle an approval",
        }
    }
}

impl EffectIdentity {
    /// Prove that the settling transport speaks for the actor, profile, session
    /// and turn that asked for the effect. A peer route never settles work, and
    /// an operator supervises delegated, member and produced work without
    /// borrowing another operator's account.
    pub(crate) fn admit_settlement(
        &self,
        settler: &EffectActor,
        profile: &str,
        session: &str,
        execution_generation: u64,
    ) -> Result<(), Refusal> {
        if self.profile != profile || self.session != session {
            return Err(Refusal::OtherProfile);
        }
        if matches!(settler, EffectActor::Peer { .. }) {
            return Err(Refusal::ReadOnly);
        }
        if self.execution_generation != execution_generation {
            return Err(Refusal::StaleGeneration);
        }
        let allowed = match (&self.actor, settler) {
            (EffectActor::Operator { account: asked }, EffectActor::Operator { account: settling }) => {
                asked == settling
            }
            (EffectActor::Member { account: asked }, EffectActor::Member { account: settling }) => {
                asked == settling
            }
            (EffectActor::Scoped { actor: asked }, EffectActor::Scoped { actor: settling }) => asked == settling,
            (
                EffectActor::Member { .. } | EffectActor::Peer { .. } | EffectActor::Scoped { .. } | EffectActor::Producer { .. },
                settler,
            ) if settler.is_operator() => true,
            _ => false,
        };
        if allowed { Ok(()) } else { Err(Refusal::OtherActor) }
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    fn identity(actor: EffectActor, generation: u64) -> EffectIdentity {
        EffectIdentity {
            profile: "profile-a".into(),
            session: "session-a".into(),
            workspace: Some("/srv/workspace".into()),
            actor,
            execution_generation: generation,
            route_generation: Some(1),
        }
    }

    fn operator(account: Option<&str>) -> EffectActor {
        EffectActor::operator(account.map(str::to_owned))
    }

    #[test]
    fn an_operator_settles_its_own_turn_on_any_transport() {
        let owner = identity(operator(Some("issuer/subject")), 7);
        assert_eq!(owner.admit_settlement(&operator(Some("issuer/subject")), "profile-a", "session-a", 7), Ok(()));
        // A local client with no sign-in is its own actor and settles its own work.
        let local = identity(operator(None), 3);
        assert_eq!(local.admit_settlement(&operator(None), "profile-a", "session-a", 3), Ok(()));
    }

    #[test]
    fn another_account_cannot_settle_an_operator_turn() {
        let owner = identity(operator(Some("issuer/subject")), 7);
        assert_eq!(
            owner.admit_settlement(&operator(Some("issuer/other")), "profile-a", "session-a", 7),
            Err(Refusal::OtherActor)
        );
        assert_eq!(owner.admit_settlement(&operator(None), "profile-a", "session-a", 7), Err(Refusal::OtherActor));
        // A signed-in client cannot inherit an anonymous operator's approval either.
        let local = identity(operator(None), 3);
        assert_eq!(local.admit_settlement(&operator(Some("issuer/subject")), "profile-a", "session-a", 3), Err(Refusal::OtherActor));
    }

    #[test]
    fn a_stale_generation_is_refused_before_any_other_rule() {
        let owner = identity(operator(Some("issuer/subject")), 7);
        assert_eq!(
            owner.admit_settlement(&operator(Some("issuer/subject")), "profile-a", "session-a", 8),
            Err(Refusal::StaleGeneration)
        );
        assert_eq!(owner.admit_settlement(&operator(Some("issuer/other")), "profile-a", "session-a", 8), Err(Refusal::StaleGeneration));
        assert_eq!(owner.admit_settlement(&operator(None), "profile-b", "session-a", 9), Err(Refusal::OtherProfile));
        assert_eq!(owner.admit_settlement(&operator(None), "profile-a", "session-b", 9), Err(Refusal::OtherProfile));
        assert_eq!(Refusal::StaleGeneration.reason(), "stale_generation");
        assert_eq!(Refusal::OtherProfile.reason(), "unsupported_profile");
    }

    #[test]
    fn a_read_only_peer_never_settles_and_only_the_same_member_does() {
        let member = identity(EffectActor::Member { account: "issuer/member-a".into() }, 4);
        assert_eq!(member.admit_settlement(&EffectActor::Peer { actor: "issuer/member-a".into() }, "profile-a", "session-a", 4), Err(Refusal::ReadOnly));
        assert_eq!(member.admit_settlement(&EffectActor::Member { account: "issuer/member-a".into() }, "profile-a", "session-a", 4), Ok(()));
        assert_eq!(member.admit_settlement(&EffectActor::Member { account: "issuer/member-b".into() }, "profile-a", "session-a", 4), Err(Refusal::OtherActor));
        // A trusted operator supervises a member's turn.
        assert_eq!(member.admit_settlement(&operator(None), "profile-a", "session-a", 4), Ok(()));
        assert_eq!(Refusal::ReadOnly.reason(), "permission_denied");
    }

    #[test]
    fn delegated_and_produced_work_is_settled_only_by_an_operator() {
        let peer = identity(EffectActor::Peer { actor: "tenant/agent".into() }, 2);
        assert_eq!(peer.admit_settlement(&operator(None), "profile-a", "session-a", 2), Ok(()));
        assert_eq!(peer.admit_settlement(&EffectActor::Member { account: "issuer/member-a".into() }, "profile-a", "session-a", 2), Err(Refusal::OtherActor));
        let scheduled = identity(EffectActor::producer("scheduled"), 5);
        assert_eq!(scheduled.admit_settlement(&operator(None), "profile-a", "session-a", 5), Ok(()));
        assert_eq!(scheduled.admit_settlement(&EffectActor::producer("scheduled"), "profile-a", "session-a", 5), Err(Refusal::OtherActor));
        let scoped = identity(EffectActor::Scoped { actor: "limited".into() }, 6);
        assert_eq!(scoped.admit_settlement(&EffectActor::Scoped { actor: "limited".into() }, "profile-a", "session-a", 6), Ok(()));
        assert_eq!(scoped.admit_settlement(&EffectActor::Scoped { actor: "other".into() }, "profile-a", "session-a", 6), Err(Refusal::OtherActor));
        assert_eq!(scoped.admit_settlement(&operator(None), "profile-a", "session-a", 6), Ok(()));
        assert_eq!(identity(operator(None), 6).admit_settlement(&EffectActor::Scoped { actor: "limited".into() }, "profile-a", "session-a", 6), Err(Refusal::OtherActor));
        assert_eq!(Refusal::OtherActor.reason(), "approval_owned_by_another_actor");
        assert_eq!(Refusal::OtherActor.message(), "This approval was requested by another actor");
    }

    #[test]
    fn an_identity_round_trips_through_the_admission_record() {
        let original = identity(EffectActor::Member { account: "issuer/member-a".into() }, 9);
        let restored: EffectIdentity = serde_json::from_value(serde_json::to_value(&original).unwrap()).unwrap();
        assert_eq!(restored, original);
        let producer = identity(EffectActor::producer("scheduled"), 1);
        let restored: EffectIdentity = serde_json::from_value(serde_json::to_value(&producer).unwrap()).unwrap();
        assert_eq!(restored.actor, EffectActor::Producer { class: "scheduled".into() });
        // An older admission without an actor still loads.
        let legacy: EffectIdentity = serde_json::from_value(serde_json::json!({
            "profile":"p","session":"s","actor":{"kind":"operator"},"execution_generation":0
        })).unwrap();
        assert_eq!(legacy.actor, EffectActor::operator(None));
        assert_eq!(legacy.workspace, None);
        assert_eq!(legacy.route_generation, None);
    }
}

#[derive(Clone)]
pub(crate) struct Principal {
    pub profile: String,
    pub actor: String,
    pub grant: Option<Arc<SessionGrant>>,
    pub peer_route: Option<Arc<crate::peer_routes::PeerRouteGrant>>,
    pub native_route_generation: Option<u64>,
}

impl Principal {
    pub fn full(profile: String, actor: String) -> Self { Self { profile, actor, grant: None, peer_route: None, native_route_generation: None } }
    pub fn scoped(profile: String, grant: SessionGrant) -> Self {
        Self::scoped_at_route(profile, grant, crate::peer_routes::initial_route_generation())
    }
    pub fn scoped_at_route(profile: String, grant: SessionGrant, generation: u64) -> Self {
        Self { profile, actor: grant.actor.clone(), grant: Some(Arc::new(grant)), peer_route: None, native_route_generation: Some(generation) }
    }
    pub fn peer(profile: String, route: crate::peer_routes::PeerRouteGrant) -> Self {
        let actor = route.identity.actor.clone();
        let grant = SessionGrant {
            actor: actor.clone(),
            sessions: BTreeSet::from([route.session_id.clone()]),
            operations: BTreeSet::from([SessionOperation::Discover, SessionOperation::Read, SessionOperation::Submit]),
        };
        Self { profile, actor, grant: Some(Arc::new(grant)), peer_route: Some(Arc::new(route)), native_route_generation: None }
    }
}

/// This allowlist is shared by dispatch and discovery. None means unavailable.
pub(crate) fn operation(method: &str) -> Option<SessionOperation> {
    use SessionOperation::*;
    Some(match method {
        "rpc.discover" | "runtime.describe" | "session.list" | "session.active_list" => Discover,
        "session.resume" | "session.activate" | "session.close" | "session.detach" | "session.account_usage" | "session.history" | "session.info" | "session.status" | "session.export" | "session.transcript" | "session.stats" |
        "session.events.since" | "session.events.stats" | "prompt.receipt" | "session.control.read" | "approval.pending" | "approval.received" | "rollback.session_diff" => Read,
        "prompt.submit" => Submit,
        "prompt.background" => Submit,
        "session.interrupt" | "prompt.cancel" | "prompt.replace_queued" | "prompt.steer_queued" | "session.steer" |
        "session.redirect" | "clarify.respond" | "session.control" | "session.cwd.set" | "approval.respond" | "prompt.resolve_unknown" |
        "prompt.resume_parked" => Control,
        _ => return None,
    })
}

pub(crate) fn handshake(method: &str) -> bool {
    matches!(method, "ping" | "gateway.ping" | "gateway.capabilities" | "client.capabilities")
}
