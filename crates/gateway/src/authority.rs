//! Durable admission and ordered execution for a gateway-owned session.
use super::*;
mod recovery;
use crate::peer_routes::{
    PeerAdmission, PeerIdentity, PeerRouteGrant, RouteHandoff, SessionRoute,
    initial_route_generation, is_initial_route_generation,
};
use super::session_loop::{LoopMutation, LoopOccurrence, LoopState};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct GroupMember {
    pub(super) round: String,
    pub(super) name: String,
    pub(super) display: String,
    pub(super) title: String,
    pub(super) first: bool,
}

enum QueueClaimSource {
    Connector,
    NativeWake,
    Worker,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct ChannelExecution {
    pub tools: bool,
    pub interactive: bool,
    #[serde(skip)]
    pub model: Option<String>,
    #[serde(skip)]
    pub provider: Option<Config>,
    #[serde(skip)]
    pub provider_group: Option<String>,
    #[serde(skip)]
    pub model_route_pinned: bool,
    #[serde(skip)]
    pub policy: hermes_engine::ChannelTurnPolicy,
    #[serde(skip)]
    pub first_tool_feedback: Option<messaging::FirstToolFeedback>,
    #[serde(skip)]
    pub approval_context: Option<messaging::ToolApprovalContext>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Receipt {
    pub(super) id: String,
    pub(super) input_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) loop_occurrence: Option<LoopOccurrence>,
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_text_digest: Option<[u8; 32]>,
    pub(super) attachments: Vec<Attachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rewound_attachments_digest: Option<[u8; 32]>,
    pub(super) model: String,
    pub(super) options: GenerationOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) admitted_endpoint: Option<provider_catalog::ModelEndpoint>,
    sequence: u64,
    pub(super) generation: u64,
    #[serde(default = "initial_route_generation", skip_serializing_if = "is_initial_route_generation")]
    pub(super) route_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) peer_admission: Option<PeerAdmission>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner_epoch: Option<u64>,
    pub(super) status: String,
    pub(super) outcome: Option<String>,
    pub(super) result: Option<Value>,
    pub(super) turn_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_turn_hint: Option<usize>,
    pub(super) admitted_ns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) committed_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) python_selection: Option<python_memory::PythonSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) python_delivery: Option<python_memory::PythonDelivery>,
    #[serde(default)]
    pub(super) unattended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) model_route_pinned: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) channel: Option<ChannelExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) capture: Option<PendingMemoryCapture>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) memory_retention: Option<hermes_engine::memory_capture::MemoryRetentionBinding>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) ordinary_chat: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) group: Option<GroupMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) member_turn: Option<teams::MemberTurn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) verified_login: Option<auth::mercury::VerifiedLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) governed_memory: Option<governed_memory::ProtectedRoute>,
    /// Who asked for this turn and where it runs. Recorded at admission so every
    /// later effect the owner performs for it, including after restart, can prove
    /// which profile, session, workspace, actor and generation it speaks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) actor: Option<EffectActor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) workspace: Option<String>,
}

impl Receipt {
    /// The identity an effect of this turn is performed under.
    pub(super) fn effect_identity(&self, profile: &str, sid: &str, route_generation: u64) -> Option<EffectIdentity> {
        self.actor.as_ref().map(|actor| EffectIdentity {
            profile: profile.to_owned(),
            session: sid.to_owned(),
            workspace: self.workspace.clone(),
            actor: actor.clone(),
            execution_generation: self.generation,
            route_generation: Some(route_generation),
        })
    }

    fn group_round_outcome(&self, running: bool) -> GroupRoundOutcome<'_> {
        let status = match self.status.as_str() {
            "queued" => "pending",
            "started" if running => "pending",
            "started" => "unknown",
            "terminal" => self.outcome.as_deref().unwrap_or("unknown"),
            status => status,
        };
        let error = self.result.as_ref().and_then(|value| {
            value["error"].as_str().or_else(|| value["reason"].as_str())
        });
        GroupRoundOutcome { status, error }
    }

    pub(super) fn bound_route(&self, home: &Path, mut current: Config) -> Result<hermes_engine::inference::ProviderRoute> {
        if let Some(endpoint) = &self.admitted_endpoint {
            current = endpoint.load(home, &current)?;
        } else if self.channel.is_none()
            && (self.options.provider_group.is_some() || current.kind == hermes_engine::ProviderKind::CliProxyApi)
        {
            anyhow::bail!("The older admission has no saved provider binding. Select a provider and submit it again.");
        }
        current.model.clone_from(&self.model);
        Ok(hermes_engine::inference::ProviderRoute::new(current, self.options.provider_group.clone()))
    }

    fn matches_submission(&self, candidate: &Receipt) -> bool {
        let text_matches = match self.original_text_digest {
            Some(original) => ring::digest::digest(&ring::digest::SHA256, candidate.text.as_bytes()).as_ref() == original,
            None => self.text == candidate.text,
        };
        let attachments_match = match self.rewound_attachments_digest {
            Some(original) => serde_json::to_vec(&candidate.attachments).is_ok_and(|bytes| {
                ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref() == original
            }),
            None => self.attachments == candidate.attachments,
        };
        text_matches && attachments_match && self.unattended == candidate.unattended
    }

    fn remember_original_text(&mut self) {
        if self.input_id.is_some() && self.original_text_digest.is_none() {
            let digest = ring::digest::digest(&ring::digest::SHA256, self.text.as_bytes());
            self.original_text_digest = Some(digest.as_ref().try_into().expect("SHA-256 digest has 32 bytes"));
        }
    }

    pub(super) fn replace_queued_text(&mut self, text: &str) {
        self.remember_original_text();
        self.text = text.to_owned();
    }

    pub(super) fn redact_rewound_payload(&mut self) -> Result<()> {
        self.remember_original_text();
        if self.input_id.is_some() {
            let bytes = serde_json::to_vec(&self.attachments)?;
            let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
            self.rewound_attachments_digest = Some(digest.as_ref().try_into().expect("SHA-256 digest has 32 bytes"));
        }
        self.text.clear();
        self.attachments.clear();
        Ok(())
    }

    pub(super) fn value(&self, profile: &str, sid: &str, authority_epoch: u64, include_result: bool) -> Value {
        // The claim remains attributable to its original owner after recovery.
        // Earlier Rust records used epoch 1 and did not serialize it.
        let epoch = self.owner_epoch.or((self.generation > 0).then_some(1)).unwrap_or(authority_epoch);
        let mut result = json!({"admission_id":self.id,"ref":{"profile_id":profile,"session_id":sid},
            "sequence":self.sequence,"status":self.status,"outcome":self.outcome,
            "authority_epoch":epoch,"execution_generation":self.generation,"route_generation":self.route_generation});
        if let Some(occurrence) = &self.loop_occurrence {
            result["loop_occurrence"] = json!(occurrence);
        }
        if let Some(group) = &self.group {
            result["group_round_id"] = json!(group.round);
        }
        if include_result {
            result["result"] = json!(self.result);
            if let Some(delivery) = self.python_delivery {
                result["memory_delivery"] = json!(delivery);
            }
        }
        result
    }

    pub(super) fn peer_value(&self, profile: &str, sid: &str, authority_epoch: u64) -> Value {
        let mut receipt = self.value(profile, sid, authority_epoch, true);
        if let Some(peer) = &self.peer_admission {
            receipt["peer"] = json!(peer.identity);
            receipt["request_id"] = json!(peer.request_id);
        }
        receipt
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Authority {
    version: u32,
    pub(super) generation: u64,
    pub(super) receipts: VecDeque<Receipt>,
    #[serde(default)]
    pub(super) route: SessionRoute,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(super) handoffs: VecDeque<RouteHandoff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session_loop: Option<LoopState>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(super) loop_mutations: VecDeque<LoopMutation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) source_rewinds: Vec<memory_capture::CommittedRewind>,
    #[serde(default)]
    imported_queue: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) staged: BTreeMap<String,Attachment>,
    /// When each turn of a restored chat was sent, by turn index. A restore keeps no receipts, which
    /// belong to the gateway that admitted the work.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) restored_times: BTreeMap<usize, i64>,
}

impl Default for Authority {
    fn default() -> Self {
        Self {
            version: 1,
            generation: 0,
            receipts: VecDeque::new(),
            route: SessionRoute::default(),
            handoffs: VecDeque::new(),
            session_loop: None,
            loop_mutations: VecDeque::new(),
            source_rewinds: Vec::new(),
            imported_queue: false,
            staged: BTreeMap::new(),
            restored_times: BTreeMap::new(),
        }
    }
}

impl Authority {
    pub(super) fn recover(
        writer: &ConversationWriter,
        dir: &Path,
        settings: &Settings,
        turns: usize,
        hosted_rooms: bool,
    ) -> Result<Self> {
        let mut authority: Self = writer
            .authority()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        ensure!(
            authority.version == 1,
            "Unsupported gateway admission record"
        );
        let mut changed = false;
        authority.generation = authority
            .generation
            .max(settings.execution_generation)
            .max(turns as u64);
        for receipt in &mut authority.receipts {
            if receipt.admitted_endpoint.is_none()
                && receipt.status != "terminal"
                && receipt.channel.is_none()
                && let Some(endpoint) = &settings.model_endpoint
            {
                receipt.admitted_endpoint = Some(endpoint.clone());
                changed = true;
            }
            // Older migration records stored an unverified desktop index in the committed slot.
            if receipt.admitted_ns == 0 && receipt.turn_index.is_some()
                && receipt.input_id.as_deref().is_some_and(|id| id.starts_with("legacy-queue-v1-"))
                && (receipt.status == "unknown" || receipt.result.as_ref().is_some_and(|v| v["unknown_execution"] == true))
            {
                receipt.legacy_turn_hint = receipt.turn_index.take();
                changed = true;
            }
            if receipt.status == "started" {
                receipt.status = "unknown".into();
                changed = true;
            }
        }
        changed |= authority.cancel_unavailable_hosted_queue(hosted_rooms);
        if let Some(state) = authority.session_loop.as_mut()
            && let Some(occurrence) = state.active.clone()
            && authority.receipts.iter().any(|receipt| {
                receipt.status == "unknown" && receipt.loop_occurrence.as_ref() == Some(&occurrence)
            })
        {
            state.settle(&occurrence, "unknown", "", None, chrono::Utc::now().timestamp_millis());
            changed = true;
        }
        if !authority.imported_queue && authority.allows_background() {
            match fs::read(dir.join("queued-prompts.json")) {
                Ok(bytes) => {
                    authority.import_legacy(serde_json::from_slice(&bytes)?, settings)?;
                    authority.imported_queue = true;
                    changed = true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if changed {
            authority.persist(writer, None)?;
        }
        Ok(authority)
    }

    fn import_legacy(&mut self, queue: LegacyQueue, settings: &Settings) -> Result<()> {
        let pending = queue
            .in_flight
            .into_iter()
            .map(|claim| (claim.entry, Some(claim.turn_index)))
            .chain(queue.entries.into_iter().map(|entry| (entry, None)));
        for (entry, turn_index) in pending {
            Attachment::validate_set(&entry.attachments)?;
            self.receipts.push_back(Receipt {
                loop_occurrence: None,
                id: new_id(),
                input_id: Some(format!("legacy-queue-v1-{}", entry.id)),
                sequence: self.receipts.len() as u64 + 1,
                text: entry.text,
                original_text_digest: None,
                attachments: entry.attachments,
                rewound_attachments_digest: None,
                options: settings.generation_options.clone(),
                model: settings.model.clone().unwrap_or_default(),
                admitted_endpoint: settings.model_endpoint.clone(),
                generation: if turn_index.is_some() {
                    self.generation
                } else {
                    0
                },
                route_generation: self.route.generation,
                peer_admission: None,
                owner_epoch: turn_index.is_some().then_some(1),
                status: if turn_index.is_some() {
                    "unknown"
                } else {
                    "parked"
                }
                .into(),
                outcome: None,
                result: None,
                turn_index: None,
                legacy_turn_hint: turn_index,
                admitted_ns: 0,
                committed_ns: None,
                python_selection: None,
                python_delivery: None,
                unattended: false,
                model_route_pinned: None,
                channel: None,
                ordinary_chat: false,
                member_turn: None,
                verified_login: None,
                governed_memory: None,
                capture: None,
                memory_retention: None,
                group: None,
                actor: Some(EffectActor::producer("legacy-queue")),
                workspace: settings.cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned()),
            });
        }
        Ok(())
    }

    pub(super) fn pending(&self, profile: &str, sid: &str, authority_epoch: u64) -> Value {
        json!(
            self.receipts
                .iter()
                .filter(|item| item.status != "terminal")
                .map(|item| {
                    let mut row = item.value(profile, sid, authority_epoch, false);
                    row["text"] = json!(item.text);
                    row["turn_index"] = json!(item.turn_index);
                    if let Some(hint) = item.legacy_turn_hint { row["legacy_turn_index"] = json!(hint); }
                    row["model"] = json!(item.model);
                    row["attachments"] = json!(item.attachments);
                    row["submission_id"] = json!(item.input_id);
                    row
                })
                .collect::<Vec<_>>()
        )
    }

    pub(super) fn implicit_group_round(&self, active: Option<&str>) -> Option<&str> {
        let receipt = match active {
            Some(id) => self.receipts.iter().find(|receipt| receipt.id == id),
            // A parked or unknown head blocks the queue; do not skip it.
            None => self.receipts.iter().find(|receipt| receipt.status != "terminal")
                .filter(|receipt| receipt.status == "queued"),
        }?;
        receipt.group.as_ref().map(|group| group.round.as_str())
    }

    pub(super) fn group_round(&self, round: &str, running: bool) -> Option<GroupRoundOutcome<'_>> {
        let mut members = self.receipts.iter()
            .skip_while(|receipt| receipt.id != round)
            .take_while(|receipt| receipt.group.as_ref().is_some_and(|group| group.round == round))
            .peekable();
        members.peek()?;
        // Use the first unfinished or unsuccessful member, not the last receipt:
        // a failure can cancel several later members in the same commit.
        Some(members
            .find(|member| member.outcome.as_deref() != Some("complete"))
            .map_or(GroupRoundOutcome { status: "complete", error: None }, |member| {
                member.group_round_outcome(running)
            }))
    }

    pub(super) fn persist(
        &self,
        writer: &ConversationWriter,
        history: Option<&History>,
    ) -> Result<()> {
        writer.commit(history, &serde_json::to_value(self)?)
    }

    pub(super) fn persist_checked(
        &self,
        writer: &ConversationWriter,
        history: &History,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        writer.commit_checked(Some(history), &serde_json::to_value(self)?, check)
    }

    pub(super) fn cancel_queued_loop_occurrences(&mut self, loop_id: &str) -> bool {
        let mut cancelled = false;
        for receipt in &mut self.receipts {
            if matches!(receipt.status.as_str(), "queued" | "parked")
                && receipt.loop_occurrence.as_ref().is_some_and(|tick| tick.loop_id == loop_id)
            {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":"Loop was paused, stopped, or replaced"}));
                cancelled = true;
            }
        }
        cancelled
    }

    pub(super) fn park_queued(&mut self) {
        for receipt in self.receipts.iter_mut().filter(|receipt| receipt.status == "queued") {
            receipt.status = "parked".into();
        }
    }

    pub(super) fn cancel_group(&mut self, round: &str) {
        for receipt in &mut self.receipts {
            if receipt.status == "queued" && receipt.group.as_ref().is_some_and(|group| group.round == round) {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":"A prior group member did not complete"}));
            }
        }
    }

    pub(super) fn allows_background(&self) -> bool {
        self.route.is_native() && is_initial_route_generation(&self.route.generation)
    }

    pub(super) fn cancel_unavailable_hosted_queue(&mut self, hosted_rooms: bool) -> bool {
        let Err(error) = self.route.check_hosted_execution(hosted_rooms) else {
            return false;
        };
        let mut changed = false;
        for receipt in &mut self.receipts {
            if matches!(receipt.status.as_str(), "queued" | "parked") {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":error.data["reason"]}));
                changed = true;
            }
        }
        changed
    }

    pub(super) fn peer_receipt(&self, admission: &PeerAdmission) -> Option<&Receipt> {
        self.receipts.iter().find(|receipt| {
            receipt.peer_admission.as_ref() == Some(admission)
                && receipt.group.as_ref().is_none_or(|member| member.first)
        })
    }

    fn claim(
        &mut self, turns: usize, authority_epoch: u64, hosted_rooms: bool,
        allow_loop: impl FnOnce() -> bool,
    ) -> Option<Receipt> {
        self.route.check_hosted_execution(hosted_rooms).ok()?;
        let allows_scheduled_work = self.allows_background();
        let head = self
            .receipts
            .iter_mut()
            .find(|item| item.status != "terminal")?;
        if head.status != "queued" || !self.route.matches_receipt(head)
            || (head.loop_occurrence.is_some() && (!allows_scheduled_work || !allow_loop()))
        {
            return None;
        }
        self.generation += 1;
        head.generation = self.generation;
        head.owner_epoch = Some(authority_epoch);
        head.status = "started".into();
        head.turn_index = Some(turns);
        if head.admitted_ns == 0 { head.admitted_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0); }
        Some(head.clone())
    }
}

#[derive(Deserialize)]
struct LegacyQueue {
    entries: Vec<LegacyEntry>,
    in_flight: Option<LegacyClaim>,
}
#[derive(Deserialize)]
struct LegacyClaim {
    entry: LegacyEntry,
    turn_index: usize,
}
#[derive(Deserialize)]
struct LegacyEntry {
    id: u64,
    text: String,
    #[serde(default)]
    attachments: Vec<Attachment>,
}

enum AdmissionOrigin {
    Loop(LoopOccurrence),
    Chat { login: Option<auth::mercury::VerifiedLogin>, expected_route_generation: Option<u64>, actor: EffectActor },
    Member {
        actor: teams::MemberTurn,
        login: auth::mercury::VerifiedLogin,
        expected_route_generation: Option<u64>,
    },
    Background { unattended: bool, model_route_pinned: bool },
    Channel,
    Telegram,
    Peer { admission: PeerAdmission, grant: PeerRouteGrant },
}

impl AdmissionOrigin {
    /// The actor this admission belongs to. A producer class is never an operator:
    /// only an operator may settle its approvals or publish on its behalf.
    fn actor(&self) -> EffectActor {
        match self {
            Self::Chat { actor, .. } => actor.clone(),
            Self::Member { actor, .. } => EffectActor::Member { account: EffectActor::account(actor.account()) },
            Self::Peer { admission, .. } => EffectActor::Peer { actor: admission.identity.actor.clone() },
            Self::Loop(_) => EffectActor::producer("scheduled"),
            Self::Background { .. } => EffectActor::producer("delegated"),
            Self::Channel => EffectActor::producer("channel"),
            Self::Telegram => EffectActor::producer("telegram"),
        }
    }

    fn check_route(&self, view: &View, hosted_rooms: bool) -> Result<(), RpcError> {
        let authority = &view.authority;
        let allowed = match self {
            Self::Chat { expected_route_generation, .. }
            | Self::Member { expected_route_generation, .. } => {
                authority.route.is_native()
                    && expected_route_generation.unwrap_or_else(initial_route_generation)
                        == authority.route.generation
            }
            Self::Peer { grant, .. } => {
                return authority.route.check_peer(grant, hosted_rooms).map_err(|error| {
                    if !grant.hosted_room && error.data["reason"] == "stale_route" {
                        stale_route(view)
                    } else {
                        error
                    }
                });
            }
            Self::Loop(_) | Self::Background { .. } | Self::Channel | Self::Telegram => authority.allows_background(),
        };
        if allowed { Ok(()) } else { Err(stale_route(view)) }
    }
}

fn stale_route(view: &View) -> RpcError {
    let mut error = RpcError::fenced("stale_route", "The session route changed; refresh before submitting work", view);
    error.data["route_generation"] = json!(view.authority.route.generation);
    error
}

struct SubmissionFence {
    instance: String,
    revision: u64,
    generation: u64,
}

impl Shared {
    pub(super) async fn attach_file(&self, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let name = required_string(params, "name")?.to_owned();
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let expected = params.get("expected_route_generation").map(|v| v.as_u64().filter(|n| *n > 0)
            .ok_or_else(|| RpcError::invalid("expected_route_generation must be a positive integer"))).transpose()?.unwrap_or_else(initial_route_generation);
        let mut view = lock(&session.view);
        if !view.authority.route.is_native() || view.authority.route.generation != expected {
            return Err(stale_route(&view));
        }
        self.member_session_publication(peer.member, &summary, &["view_session", "attach_files"], || {
            let attachment = if let Some(descriptor) = params.get("staged_upload").filter(|v| !v.is_null()) {
                let source = if let Some(member) = peer.member {
                    upload::resolve_scoped(&session.dir, member.member(), descriptor)
                } else {
                    upload::resolve_staged(self.library.root(), descriptor)
                }.map_err(|_| RpcError::invalid("Invalid or unavailable staged upload"))?;
                let mut snapshot = Attachment::capture(&session.dir,&source).map_err(|e| RpcError::invalid(e.to_string()))?;
                snapshot.name = name;
                snapshot
            } else {
                Attachment::capture_data_url(&session.dir,name,required_string(params,"data_url")?).map_err(|e| RpcError::invalid(e.to_string()))?
            };
            let path = attachment.snapshot_path(&session.dir).map_err(|e| RpcError::invalid(e.to_string()))?;
            let key = path.to_string_lossy().into_owned();
            if view.authority.staged.get(&key) != Some(&attachment) {
                let mut next = view.authority.clone();
                next.staged.insert(key.clone(),attachment.clone());
                next.persist(&session.writer,None).map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok(json!({"attached":true,"uploaded":true,"path":path,"name":attachment.name,
                "ref_text":format!("@file:{key}"),"attachment":attachment}))
        })
    }

    pub(super) async fn submit(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        self.submit_chat(params, Some(peer), peer.verified_identity.clone()).await
    }

    pub(super) async fn submit_http(
        self: &Arc<Self>,
        params: &Value,
        login: Option<auth::mercury::VerifiedLogin>,
    ) -> RpcResult {
        required_string(params, "submission_id")?;
        self.submit_chat(params, None, login).await
    }

    async fn submit_chat(
        self: &Arc<Self>,
        params: &Value,
        peer: Option<&Peer>,
        login: Option<auth::mercury::VerifiedLogin>,
    ) -> RpcResult {
        reject_options(
            params,
            &[
                "api_text",
                "model_override",
                "turn_author",
                "voice_context",
                "voice_turn",
                "truncate_before_row_id",
                "truncate_before_user_ordinal",
                "truncate_before_message_id",
                "confirm_truncate",
                "display_kind",
            ],
        )?;
        let text = required_string(params, "text")?.trim().to_owned();
        let expected_route_generation = params.get("expected_route_generation").map(|value| {
            value.as_u64().filter(|generation| *generation > 0)
                .ok_or_else(|| RpcError::invalid("expected_route_generation must be a positive integer"))
        }).transpose()?;
        let session = match peer {
            Some(peer) => self.attached(params, peer).await?,
            None => self.resolve(params).await?,
        };
        let mut attachments = Vec::new();
        {
            let view = lock(&session.view);
            if let Some(raw) = params.get("attachments").filter(|v| !v.is_null()) {
                for item in raw.as_array().ok_or_else(||RpcError::invalid("attachments must be an array"))? {
                    let attachment = if let Some(path) = item["path"].as_str() {
                        let staged = view.authority.staged.get(path).ok_or_else(||RpcError::invalid("File was not staged in this session"))?;
                        if item["mime"].as_str().is_some_and(|mime| mime!=staged.media_type) { return Err(RpcError::invalid("Mismatched attachment type")); }
                        staged.clone()
                    } else {
                        serde_json::from_value(item.clone()).map_err(|e| RpcError::invalid(e.to_string()))?
                    };
                    attachments.push(attachment);
                }
            }
            // Stock composers send ordinary files as standalone @file lines
            // and also send explicit {path,mime} references for images.
            for path in text.lines().filter_map(|line| line.trim().strip_prefix("@file:")) {
                if let Some(staged) = view.authority.staged.get(path) && !attachments.contains(staged) { attachments.push(staged.clone()); }
            }
        }
        let member = peer.and_then(|peer| peer.member);
        if let Some(actor) = member && !attachments.is_empty() {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["use_session", "attach_files"])?;
            let view = lock(&session.view);
            if attachments.iter().any(|attachment| !view.authority.staged.values().any(|staged| staged == attachment)) {
                return Err(RpcError::invalid("A member attachment must be staged in this conversation"));
            }
        }
        Attachment::validate_set(&attachments).map_err(|e| RpcError::invalid(e.to_string()))?;
        if (text.is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a message or a staged attachment within the prompt limit",
            ));
        }
        let input = optional_string(params, "submission_id")?
            .or(optional_string(params, "input_id")?)
            .map(str::to_owned);
        if matches!(&input,Some(s) if s.is_empty() || s.len()>256) {
            return Err(RpcError::invalid(
                "submission identity must contain 1-256 bytes",
            ));
        }
        let queue = params["queued"].as_bool().unwrap_or(false);
        let canonical = peer.is_none_or(|peer| peer.canonical);
        if queue && !canonical {
            return Err(RpcError::unsupported(
                "Queueing requires the native gateway protocol",
            ));
        }
        if let Some(peer) = peer && !peer.canonical {
            let sid = required_string(params, "session_id")?;
            let sessions = self.sessions.lock().await;
            if !sessions.get(sid).is_some_and(|live| Arc::ptr_eq(live, &session)) {
                return Err(RpcError::new(4004, "not_found", "The live session was removed"));
            }
            peer.subscribe(&session, sid);
        }
        let fence = if let Some(instance) = params.get("expected_instance_id") {
            Some(SubmissionFence {
                instance: instance.as_str().filter(|s| !s.is_empty()).ok_or_else(|| RpcError::invalid("Invalid expected_instance_id"))?.into(),
                revision: params["expected_revision"].as_u64().ok_or_else(|| RpcError::invalid("expected_revision is required"))?,
                generation: params["expected_generation"].as_u64().ok_or_else(|| RpcError::invalid("expected_generation is required"))?,
            })
        } else { None };
        let expected_route_generation = peer.and_then(Peer::native_route_generation).or(expected_route_generation);
        let origin = if let Some(actor) = member {
            let login = login.ok_or_else(teams::denied)?;
            let summary = lock(&session.summary).clone();
            let actor = self.member_turn_at_admission(&actor, login.identity().clone(), &summary, !attachments.is_empty())?;
            AdmissionOrigin::Member { actor, login, expected_route_generation }
        } else {
            let actor = peer.map(Peer::effect_actor).unwrap_or_else(|| EffectActor::operator(
                login.as_ref().map(|login| EffectActor::account(login.identity())),
            ));
            AdmissionOrigin::Chat { login, expected_route_generation, actor }
        };
        let input = member.zip(input.as_deref()).map_or(input.clone(), |(actor, id)| {
            Some(format!("teams:{}:{id}", actor.member()))
        });
        let receipt = self.admit(session, text, attachments, input, queue, origin, fence).await?;
        if canonical { Ok(receipt) } else { Ok(json!({"status":"streaming","admission_id":receipt["admission_id"]})) }
    }

    pub(super) async fn submit_peer(self: &Arc<Self>, params: &Value, grant: &PeerRouteGrant) -> RpcResult {
        let session_id = required_string(params, "session_id")?;
        let identity: PeerIdentity = serde_json::from_value(params["peer"].clone())
            .map_err(|_| RpcError::invalid("peer must identify the agent, tenant, actor, and context"))?;
        if session_id != grant.session_id.as_str() || identity != grant.identity {
            return Err(RpcError::new(4403, "permission_denied", "Peer request is outside the route grant"));
        }
        let route_generation = params["route_generation"].as_u64().filter(|generation| *generation > 0)
            .ok_or_else(|| RpcError::invalid("route_generation must be a positive integer"))?;
        if route_generation != grant.generation {
            return Err(RpcError::new(4001, "stale_route", "The request generation must match the route grant"));
        }
        let request_id = required_string(params, "request_id")?;
        if request_id.trim().is_empty() || request_id.len() > 256 || request_id.chars().any(char::is_control) {
            return Err(RpcError::invalid("request_id must contain 1-256 bytes without control characters"));
        }
        let text = required_string(params, "text")?;
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("Enter a message within the prompt limit"));
        }
        let session = self.session(session_id).await?;
        let origin = AdmissionOrigin::Peer {
            admission: PeerAdmission { identity: grant.identity.clone(), request_id: request_id.into() },
            grant: grant.clone(),
        };
        self.admit(session, text.into(), Vec::new(), None, true, origin, None).await
    }

    pub(crate) async fn submit_background(self: &Arc<Self>, session: Arc<LiveSession>, text: String, submission_id: String, unattended: bool, model_route_pinned: bool) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES || submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid("Invalid background submission"));
        }
        self.admit(session, text, Vec::new(), Some(submission_id), true, AdmissionOrigin::Background { unattended, model_route_pinned }, None).await
    }

    pub(super) async fn submit_loop(
        self: &Arc<Self>, session: Arc<LiveSession>, occurrence: LoopOccurrence,
    ) -> RpcResult {
        self.admit(session, String::new(), Vec::new(), None, true, AdmissionOrigin::Loop(occurrence), None).await
    }

    pub(super) async fn submit_channel(
        self: &Arc<Self>, session: Arc<LiveSession>, text: String, attachments: Vec<Attachment>, id: String,
    ) -> RpcResult {
        Attachment::validate_set(&attachments).map_err(|error| RpcError::invalid(error.to_string()))?;
        if (text.trim().is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("Invalid channel input"));
        }
        self.admit(session, text, attachments, Some(id), true, AdmissionOrigin::Channel, None).await
    }

    pub(super) fn start_channel_turn(
        self: &Arc<Self>, session: Arc<LiveSession>, id: &str, permissions: ChannelExecution,
    ) -> Result<()> {
        let _admissions = lock(&self.admissions);
        if let Some(first) = self.claim_channel(&session, id, permissions)? {
            self.register_worker(session, first);
        }
        Ok(())
    }

    pub(super) fn claim_channel(&self, session: &LiveSession, id: &str, permissions: ChannelExecution) -> Result<Option<Receipt>> {
        ensure!(lock(&session.settings).channel_route.is_some(), "Expected a channel session");
        self.claim_pending_locked(session, Some((id, permissions)), QueueClaimSource::Connector)
    }

    /// Settle a withdrawn channel input without claiming a turn. A running
    /// receipt must settle through its own worker.
    pub(super) fn retire_channel_submission(&self, session: &LiveSession, id: &str, reason: &str) -> Result<bool> {
        ensure!(lock(&session.settings).channel_route.is_some(), "Expected a channel session");
        let mut view = lock(&session.view);
        let mut next = view.authority.clone();
        let Some(receipt) = next.receipts.iter_mut().find(|receipt| receipt.input_id.as_deref() == Some(id)) else {
            return Ok(true);
        };
        match receipt.status.as_str() {
            "queued" => {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":reason}));
            }
            "terminal" => return Ok(true),
            _ => return Ok(false),
        }
        next.persist(&session.writer, None)?;
        view.authority = next;
        view.revision += 1;
        Ok(true)
    }

    pub(super) async fn submit_telegram(self: &Arc<Self>, session: Arc<LiveSession>, text: String, submission_id: String) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("Invalid Telegram submission"));
        }
        self.admit(session, text, Vec::new(), Some(submission_id), true, AdmissionOrigin::Telegram, None).await
    }

    pub(super) fn start_telegram_turn(self: &Arc<Self>, session: Arc<LiveSession>) -> Result<()> {
        let _admissions = lock(&self.admissions);
        if let Some(first) = self.claim_telegram_turn(&session)? {
            self.register_worker(session, first);
        }
        Ok(())
    }

    pub(super) fn claim_telegram_turn(&self, session: &LiveSession) -> Result<Option<Receipt>> {
        ensure!(lock(&session.settings).is_telegram_session(), "Expected a Telegram conversation");
        self.claim_pending_locked(session, None, QueueClaimSource::Connector)
    }

    pub(crate) fn submission_receipt(&self, session: &LiveSession, submission_id: &str) -> Option<Value> {
        let sid = lock(&session.summary).id.clone();
        lock(&session.view).authority.receipts.iter().find(|r|r.input_id.as_deref()==Some(submission_id)).map(|r|r.value(&self.profile_id, &sid, self.authority_epoch, true))
    }

    /// Atomically publish a completed producer turn and its source identity.
    /// Returns false when the conversation is busy. The callback persists the
    /// destination before the result is written. A matching committed result
    /// remains recoverable after handoff without repeating the callback.
    pub(crate) fn try_publish_background_turn(
        &self,
        session: &LiveSession,
        source: &str,
        turn: &hermes_engine::Turn,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        // Read the workspace before taking the view: `info`/`snapshot` hold settings
        // while waiting for view, so a publish must never take them the other way round.
        let workspace = lock(&session.settings).cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned());
        let mut view = lock(&session.view);
        let owns_route = view.authority.allows_background();
        let producer = EffectActor::producer(source);
        let source = format!("producer-result:{source}");
        let payload = serde_json::to_value(turn)?;
        if let Some(existing) = view.authority.receipts.iter().find(|r| r.input_id.as_deref() == Some(&source)) {
            ensure!(
                existing.status == "terminal" && existing.outcome.as_deref() == Some("published")
                    && existing.result.as_ref() == Some(&payload),
                "Producer identity reused for another result"
            );
            if owns_route {
                before_publish()?;
            }
            return Ok(true);
        }
        if !owns_route {
            return Err(crate::peer_routes::BackgroundRouteChanged.into());
        }
        if view.running || view.authority.receipts.iter().any(|r| r.status != "terminal") { return Ok(false); }
        let Ok(mut engine) = session.engine.try_lock() else { return Ok(false); };
        before_publish()?;
        let mut history = view.history.clone();
        let turn_index = history.turns.len();
        history.turns.push(turn.clone());
        let mut authority = view.authority.clone();
        authority.generation += 1;
        authority.receipts.push_back(Receipt {
            loop_occurrence: None,
            id: new_id(), input_id: Some(source), text: turn.prompt.clone(), original_text_digest: None, attachments: turn.attachments.clone(),
            rewound_attachments_digest: None,
            model: turn.model.clone(), options: GenerationOptions::default(), admitted_endpoint: None, sequence: authority.receipts.len() as u64 + 1,
            generation: authority.generation, owner_epoch: Some(self.authority_epoch), status: "terminal".into(), outcome: Some("published".into()),
            route_generation: authority.route.generation, peer_admission: None,
            result: Some(payload), turn_index: Some(turn_index), admitted_ns: chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0), unattended: true, model_route_pinned: None, channel: None,
            committed_ns: None, python_selection: None, python_delivery: None,
            capture: None, memory_retention: None, ordinary_chat: false, legacy_turn_hint: None, group: None, member_turn: None, verified_login: None, governed_memory: None,
            actor: Some(producer),
            workspace,
        });
        authority.persist(&session.writer, Some(&history))?;
        engine.accept_committed_history(history.clone());
        view.history = history;
        view.generation = authority.generation;
        view.revision += 1;
        view.authority = authority;
        Ok(true)
    }

    async fn admit(self: &Arc<Self>, session: Arc<LiveSession>, text:String, attachments:Vec<Attachment>, input:Option<String>, queue: bool, origin: AdmissionOrigin, fence: Option<SubmissionFence>) -> RpcResult {
        let channel = matches!(origin, AdmissionOrigin::Channel);
        let telegram = matches!(origin, AdmissionOrigin::Telegram);
        let (session_is_channel, session_is_telegram) = {
            let settings = lock(&session.settings);
            (settings.channel_route.is_some(), settings.is_telegram_session())
        };
        if channel != session_is_channel {
            return Err(RpcError::invalid("This channel conversation accepts messages through its owning adapter"));
        }
        if telegram != session_is_telegram {
            return Err(RpcError::invalid("Telegram conversations only accept messages from their connector"));
        }
        let summary = lock(&session.summary).clone();
        // Serialize group membership edits/deletion with this admission. A
        // group key is distinct from the bot profile names it contains.
        let group_keys: Vec<_> = summary.bot.iter().filter(|owner| owner.starts_with("group:")).cloned().collect();
        let _group_guards = self.bot_read_guards(&group_keys).await;
        let bot_names = match summary.bot.as_deref() {
            Some(name) if !name.starts_with("group:") => vec![name.to_owned()],
            Some(name) if name.starts_with("group:") => self.library.groups().map_err(RpcError::internal)?
                .into_iter().find(|group| group.id == name.trim_start_matches("group:"))
                .map(|group| group.members).unwrap_or_default(),
            _ => Vec::new(),
        };
        let _bot_guards = self.bot_read_guards(&bot_names).await;
        if summary.bot.is_some() {
            let registered = self.library.session(&summary.id).ok().filter(|current| current.bot == summary.bot)
                .and_then(|current| self.library.active_roster_audience(&current).ok().flatten());
            if registered.is_none() {
                return Err(RpcError::new(4004, "not_found", "The roster chat is no longer active"));
            }
        }

        if let Some(name) = summary.bot.as_deref().filter(|name| !name.starts_with("group:"))
            && !self.library.bots().map_err(RpcError::internal)?.iter().any(|bot| bot.name == name)
        {
            return Err(RpcError::new(4004, "not_found", "This bot no longer exists"));
        }
        let sid = summary.id.clone();
        let config = lock(&session.config).clone();
        let (options, accepts_profile_memory, workspace) = {
            let settings = lock(&session.settings);
            (settings.generation_options.clone(), settings.accepts_profile_memory(),
             settings.cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned()))
        };
        let (member_turn, verified_login) = match &origin {
            AdmissionOrigin::Chat { login, .. } => (None, login.clone()),
            AdmissionOrigin::Member { actor, login, .. } => (Some(actor.clone()), Some(login.clone())),
            _ => (None, None),
        };
        let actor = origin.actor();
        let governed_memory = accepts_profile_memory.then(|| {
            self.prepare_governed_memory(&session, &summary, verified_login.as_ref())
        }).flatten();
        let ordinary_chat = governed_memory.is_some() || matches!(origin, AdmissionOrigin::Chat { .. })
            && accepts_profile_memory && self.prepare_plain_memory(&session, &summary).await;
        let python_selection = if matches!(origin, AdmissionOrigin::Chat { .. })
            && attachments.is_empty()
            && hermes_engine::references::parse(&text).is_empty()
            && !hermes_engine::memory_capture::contains_inline_data(&text)
            && !config.contains_credential(&text)
            && self.python_source_is_active(&summary, &lock(&session.settings))
        {
            self.python_selection_at_admission()
        } else {
            None
        };
        let mut candidate = Receipt {
            id: new_id(),
            input_id: input,
            loop_occurrence: match &origin {
                AdmissionOrigin::Loop(occurrence) => Some(occurrence.clone()),
                _ => None,
            },
            text,
            original_text_digest: None,
            attachments,
            rewound_attachments_digest: None,
            options,
            model: config.model.clone(),
            admitted_endpoint: None,
            sequence: 0,
            generation: 0,
            route_generation: initial_route_generation(),
            peer_admission: match &origin {
                AdmissionOrigin::Peer { admission, .. } => Some(admission.clone()),
                _ => None,
            },
            owner_epoch: None,
            status: "queued".into(),
            outcome: None,
            result: None,
            turn_index: None,
            legacy_turn_hint: None,
            admitted_ns: chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
            committed_ns: None,
            python_selection,
            python_delivery: None,
            unattended: telegram || matches!(
                origin, AdmissionOrigin::Loop(_) | AdmissionOrigin::Peer { .. } | AdmissionOrigin::Background { unattended: true, .. }
            ),
            model_route_pinned: match origin {
                AdmissionOrigin::Background { model_route_pinned, .. } => Some(model_route_pinned),
                _ => None,
            },
            channel: None,
            // Freeze native memory admission at submission. REL access also checks the binding.
            ordinary_chat,
            capture: None,
            memory_retention: None,
            group: None,
            member_turn,
            verified_login,
            governed_memory,
            actor: Some(actor),
            workspace,
        };
        let started = {
            let _admissions = lock(&self.admissions);
            let settings = lock(&session.settings);
            let config = lock(&session.config);
            let mut view = lock(&session.view);
            origin.check_route(&view, self.hosted_rooms)?;
            candidate.route_generation = view.authority.route.generation;
            if matches!(origin, AdmissionOrigin::Chat { .. } | AdmissionOrigin::Member { .. }) && candidate.route_generation > 1
                && candidate.attachments.iter().any(|attachment| !view.authority.staged.values().any(|staged| staged == attachment))
            {
                return Err(RpcError::invalid("Attach files again for the current session route"));
            }
            // Compare peer request identity across transfers. An earlier route's
            // admission cannot become a new execution or report under a new lease.
            let existing = match &candidate.peer_admission {
                Some(peer) => view.authority.peer_receipt(peer),
                None => candidate.input_id.as_ref().and_then(|input| {
                    view.authority.receipts.iter().find(|receipt| {
                        receipt.peer_admission.is_none() && receipt.input_id.as_ref() == Some(input)
                    })
                }),
            };
            if let Some(existing) = existing {
                if !view.authority.route.matches_receipt(existing) {
                    return Err(stale_route(&view));
                }
                if !existing.matches_submission(&candidate) {
                    return Err(RpcError::new(
                        4001,
                        "admission_conflict",
                        "Submission identity was reused with a different payload",
                    ));
                }
                return Ok(self.admission_value(existing, &sid));
            }
            self.require_admission()?;
            if let Some(fence) = &fence {
                if fence.instance != self.instance_id {
                    return Err(RpcError::fenced("owner_changed", "The gateway restarted; reconnect before sending", &view));
                }
                if fence.revision != view.revision || fence.generation != view.generation {
                    return Err(RpcError::fenced("revision_conflict", "Session settings changed; reconnect before sending", &view));
                }
            }
            if let Some(occurrence) = &candidate.loop_occurrence {
                if let Some(existing) = view.authority.receipts.iter()
                    .find(|receipt| receipt.loop_occurrence.as_ref() == Some(occurrence))
                {
                    return Ok(existing.value(&self.profile_id, &sid, self.authority_epoch, false));
                }
                let blocked = summary.archived || summary.bot.as_deref().is_some_and(|bot| bot.starts_with("group:"));
                let due = view.authority.session_loop.as_ref().filter(|state| {
                    state.due(chrono::Utc::now().timestamp_millis()).as_ref() == Some(occurrence)
                });
                let Some(state) = due.filter(|_| !blocked) else {
                    return Ok(json!({"status":"stale"}));
                };
                candidate.text = state.wake_prompt(occurrence);
            }
            // Snapshot settings while holding the same locks as session.mutate.
            // A concurrent model change must not slip between fencing and admission.
            candidate.model = config.model.clone();
            candidate.options = settings.generation_options.clone();
            let pending = view
                .authority
                .receipts
                .iter()
                .filter(|r| r.status != "terminal")
                .count();
            if pending > 0 && !queue {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Session has pending work",
                    &view,
                ));
            }
            let members = if let Some(id) = summary.bot.as_deref().and_then(|bot| bot.strip_prefix("group:")) {
                let group = self.library.groups().map_err(RpcError::internal)?.into_iter().find(|group| group.id == id)
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Group no longer exists"))?;
                if group.members.is_empty() { return Err(RpcError::invalid("Group has no members")); }
                let bots = self.library.bots().map_err(RpcError::internal)?;
                let mut members = Vec::new();
                for name in group.members {
                    let bot = bots.iter().find(|bot| bot.name == name).ok_or_else(|| RpcError::invalid("Group member no longer exists"))?;
                    members.push((name, bot.display_name.clone()));
                }
                members
            } else { Vec::new() };
            if pending + members.len().max(1) > 51 {
                return Err(RpcError::new(4001, "queue_full", "Session queue is full"));
            }
            config
                .validate()
                .map_err(|e| RpcError::new(4001, "provider_configuration", e.to_string()))?;
            if !channel {
                candidate.admitted_endpoint = Some(match &settings.model_endpoint {
                    Some(binding) => binding.clone(),
                    None => provider_catalog::ModelEndpoint::new(None, &config)
                        .map_err(|error| RpcError::new(4001, "provider_configuration", error.to_string()))?,
                });
            }
            for file in &candidate.attachments {
                file.validate_snapshot(&session.dir)
                    .map_err(|e| RpcError::invalid(e.to_string()))?;
            }
            let mut next = view.authority.clone();
            if let Some(occurrence) = &candidate.loop_occurrence {
                next.session_loop.as_mut().expect("validated due loop").reserve(occurrence);
            }
            candidate.sequence = next.receipts.len() as u64 + 1;
            if let Some((name, display)) = members.first() {
                candidate.group = Some(GroupMember { round: candidate.id.clone(), name: name.clone(), display: display.clone(), title: summary.title.clone(), first: true });
            }
            next.receipts.push_back(candidate.clone());
            for (name, display) in members.into_iter().skip(1) {
                let mut child = candidate.clone();
                child.id = new_id();
                if child.peer_admission.is_none() {
                    child.input_id = Some(format!("group-child:{}:{}", candidate.id, next.receipts.len()));
                }
                child.text = format!("\u{2063}{display}\u{2063}@{display} — your turn. Reply to the group's last message in your own voice; the earlier replies above are from the other members.");
                child.original_text_digest = None;
                child.rewound_attachments_digest = None;
                child.attachments.clear();
                child.sequence = next.receipts.len() as u64 + 1;
                child.group = Some(GroupMember { round: candidate.id.clone(), name, display, title: summary.title.clone(), first: false });
                next.receipts.push_back(child);
            }
            // A scheduled loop submission already holds the catalog fence. A
            // regular submit may encounter an older loop at the head of the queue.
            let mut catalog = None;
            let claim = if view.running || channel || telegram {
                None
            } else {
                next.claim(view.history.turns.len(), self.authority_epoch, self.hosted_rooms, || {
                    if !matches!(origin, AdmissionOrigin::Loop(_)) {
                        catalog = self.catalog_edits.try_lock().ok();
                        if catalog.is_none() {
                            return false;
                        }
                    }
                    self.library.session(&sid).is_ok_and(|summary| !summary.archived)
                })
            };
            if claim.is_none() && next.cancel_unavailable_hosted_queue(self.hosted_rooms) {
                candidate = next.receipts.iter().find(|receipt| receipt.id == candidate.id)
                    .expect("candidate remains after queue settlement").clone();
            }
            self.publish_member_turn(candidate.member_turn.as_ref(), || next.persist(&session.writer, None))
                .map_err(|_| teams::denied())?
                .map_err(RpcError::internal)?;
            view.authority = next;
            view.revision += 1;
            self.skill_curator.note_activity();
            if let Some(receipt) = claim {
                if receipt.id == candidate.id {
                    candidate = receipt.clone();
                }
                Self::begin(&mut view, &receipt, self.shutdown.child_token());
                self.register_worker(session.clone(), receipt);
                true
            } else {
                false
            }
        };
        if !started {
            self.emit(&session, "session.info", self.info(&session));
        }
        Ok(self.admission_value(&candidate, &sid))
    }

    fn admission_value(&self, receipt: &Receipt, sid: &str) -> Value {
        if receipt.peer_admission.is_some() {
            receipt.peer_value(&self.profile_id, sid, self.authority_epoch)
        } else {
            receipt.value(&self.profile_id, sid, self.authority_epoch, false)
        }
    }

    fn begin(view: &mut View, receipt: &Receipt, cancel: CancellationToken) {
        view.generation = receipt.generation;
        view.running = true;
        view.queued_claim_failure = None;
        view.started = Some(now());
        view.cancel = Some(cancel);
        view.current_admission = Some(receipt.id.clone());
        view.turn_approval_mode = None;
        view.corrections = Some(async_channel::bounded(16));
        view.correction_receipts.clear();
    }

    pub(super) fn start_after_loop_control(self: &Arc<Self>, session: Arc<LiveSession>) -> Result<()> {
        self.start_next(session.clone())?;
        self.emit(&session, "session.info", self.info(&session));
        self.scheduler_notify.notify_one();
        Ok(())
    }

    fn claim_next(&self, session: &LiveSession, source: QueueClaimSource) -> Result<Option<Receipt>> {
        let connector_owned = {
            let settings = lock(&session.settings);
            settings.channel_route.is_some() || settings.is_telegram_session()
        };
        if connector_owned {
            return Ok(None);
        }
        self.claim_pending_locked(session, None, source)
    }

    pub(super) fn start_next(self: &Arc<Self>, session: Arc<LiveSession>) -> Result<()> {
        let _admissions = lock(&self.admissions);
        if let Some(first) = self.claim_next(&session, QueueClaimSource::NativeWake)? {
            self.register_worker(session, first);
        }
        Ok(())
    }

    pub(super) fn settle_unavailable_hosted_queue(&self, session: &LiveSession, view: &mut View) -> Result<()> {
        if view.authority.route.check_hosted_execution(self.hosted_rooms).is_ok() {
            return Ok(());
        }
        let mut next = view.authority.clone();
        if next.cancel_unavailable_hosted_queue(self.hosted_rooms) {
            next.persist(&session.writer, None)?;
            view.authority = next;
            view.revision += 1;
        }
        Ok(())
    }

    fn claim_pending_locked(
        &self, session: &LiveSession, channel: Option<(&str, ChannelExecution)>, source: QueueClaimSource,
    ) -> Result<Option<Receipt>> {
        let sid = lock(&session.summary).id.clone();
        let mut view = lock(&session.view);
        let report_failure = matches!(source, QueueClaimSource::Worker);
        self.settle_unavailable_hosted_queue(session, &mut view).inspect_err(|error| {
            if report_failure {
                self.emit_locked(session, &sid, &mut view, "error",
                    json!({"message":format!("Could not claim queued turn: {error:#}")}));
            }
        })?;
        if view.running || !self.is_accepting_work() {
            return Ok(None);
        }
        let mut next = view.authority.clone();
        if let Some((key, permissions)) = channel {
            let Some(head) = next.receipts.iter_mut().find(|receipt| receipt.status != "terminal") else {
                return Ok(None);
            };
            if head.status != "queued" || head.input_id.as_deref() != Some(key) {
                return Ok(None);
            }
            if let Some(model) = &permissions.model {
                head.model.clone_from(model);
                head.options.provider_group.clone_from(&permissions.provider_group);
            }
            head.channel = Some(permissions);
        }
        let mut catalog = None;
        let Some(claim) = next.claim(view.history.turns.len(), self.authority_epoch, self.hosted_rooms, || {
            // Archive takes the opposite lock order. A busy catalog leaves the
            // loop queued for the scheduler to retry.
            catalog = self.catalog_edits.try_lock().ok();
            catalog.is_some() && self.library.session(&sid).is_ok_and(|summary| !summary.archived)
        }) else {
            return Ok(None);
        };
        let retain_failure = !matches!(source, QueueClaimSource::Connector) && view.authority.route.is_native();
        next.persist(&session.writer, None).inspect_err(|error| {
            if report_failure || retain_failure {
                // The claim is not published, so use its identity from the
                // attempted transaction, not the preceding turn or a later head.
                let mut payload = json!({
                    "reason":"queued_claim_failed","admission_id":claim.id,
                    "message":format!("Could not claim queued turn: {error:#}"),
                });
                if let Some(group) = &claim.group {
                    payload["group_round_id"] = json!(group.round);
                }
                if report_failure {
                    self.emit_scoped_locked(session, &sid, &mut view, "error", payload.clone(), EventScope::Session);
                }
                if retain_failure {
                    view.queued_claim_failure = Some(payload);
                }
            }
        })?;
        view.authority = next;
        view.revision += 1;
        self.skill_curator.note_activity();
        Self::begin(&mut view, &claim, self.shutdown.child_token());
        Ok(Some(claim))
    }

    #[cfg(test)]
    pub(super) async fn spawn_worker(self: &Arc<Self>, session: Arc<LiveSession>, first: Receipt) {
        self.register_worker(session, first);
    }

    fn register_worker(self: &Arc<Self>, session: Arc<LiveSession>, first: Receipt) {
        let mut tasks = lock(&self.turns);
        tasks.retain(|t| !t.is_finished());
        let owner = self.clone();
        tasks.push(tokio::spawn(async move {
            let mut admission = first;
            loop {
                let config = if let Some(provider) = admission.channel.as_ref().and_then(|channel| channel.provider.clone()) {
                    provider
                } else {
                    let current = lock(&session.config).clone();
                    admission.bound_route(owner.library.root(), current)
                        .map(|route| route.config)
                        .unwrap_or_else(|_| provider_catalog::changed_provider(admission.model.clone()))
                };
                let cancel = lock(&session.view)
                    .cancel
                    .clone()
                    .expect("claimed turn has cancellation token");
                if !owner
                    .clone()
                    .run_turn(session.clone(), config, admission, cancel)
                    .await
                {
                    break;
                }
                let claimed = {
                    let _admissions = lock(&owner.admissions);
                    owner.claim_next(&session, QueueClaimSource::Worker)
                };
                match claimed {
                    Ok(Some(next)) => admission = next,
                    Ok(None) | Err(_) => break,
                }
            }
        }));
    }

    pub(super) async fn resume_parked(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported("A native session is required"));
        }
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        // Serialize group membership edits/deletion with this admission. A
        // group key is distinct from the bot profile names it contains.
        let group_keys: Vec<_> = summary.bot.iter().filter(|owner| owner.starts_with("group:")).cloned().collect();
        let _group_guards = self.bot_read_guards(&group_keys).await;
        let bot_names = match summary.bot.as_deref() {
            Some(name) if !name.starts_with("group:") => vec![name.to_owned()],
            Some(name) if name.starts_with("group:") => self.library.groups().map_err(RpcError::internal)?
                .into_iter().find(|group| group.id == name.trim_start_matches("group:"))
                .map(|group| group.members).unwrap_or_default(),
            _ => Vec::new(),
        };
        let _bot_guards = self.bot_read_guards(&bot_names).await;
        if summary.bot.is_some() {
            let registered = self.library.session(&summary.id).ok().filter(|current| current.bot == summary.bot)
                .and_then(|current| self.library.active_roster_audience(&current).ok().flatten());
            if registered.is_none() {
                return Err(RpcError::new(4004, "not_found", "The roster chat is no longer active"));
            }
        }

        if let Some(name) = summary.bot.as_deref().filter(|name| !name.starts_with("group:"))
            && !self.library.bots().map_err(RpcError::internal)?.iter().any(|bot| bot.name == name)
        {
            return Err(RpcError::new(4004, "not_found", "This bot no longer exists; the prompt remains parked"));
        }
        let sid = summary.id.clone();
        let id = required_string(params, "admission_id")?;
        let result = {
            let _admissions = lock(&self.admissions);
            let mut view = lock(&session.view);
            peer.check_native_route(&view)?;
            if view.authority.route.hosted_room.is_some() {
                return Err(stale_route(&view));
            }
            let mut next = view.authority.clone();
            let index = next.receipts.iter().position(|receipt| receipt.id == id)
                .ok_or_else(|| RpcError::new(4004, "not_found", "No such admission"))?;
            if !next.route.matches_receipt(&next.receipts[index]) {
                return Err(stale_route(&view));
            }
            if next.receipts[index].status != "parked" {
                return Ok(next.receipts[index].value(&self.profile_id, &sid, self.authority_epoch, false));
            }
            self.require_admission()?;
            let mut root = next.receipts[index].clone();
            root.member_turn = self.refresh_member_turn(root.member_turn.as_ref(), peer, &summary)?;
            if let Some(login) = peer.verified_identity.as_ref()
                && root.verified_login.as_ref().is_some_and(|prior| prior.identity() == login.identity())
            {
                root.verified_login = Some(login.clone());
            }
            root.status = "queued".into();
            if root.model.is_empty() { root.model = self.provider().model.clone(); }
            let mut children = Vec::new();
            if let Some(group_id) = summary.bot.as_deref().and_then(|bot| bot.strip_prefix("group:"))
                && root.group.is_none() {
                let group = self.library.groups().map_err(RpcError::internal)?.into_iter().find(|group| group.id == group_id)
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Group no longer exists; the prompt remains parked"))?;
                if group.members.is_empty() { return Err(RpcError::invalid("Group has no members; the prompt remains parked")); }
                let bots = self.library.bots().map_err(RpcError::internal)?;
                let mut members = Vec::new();
                for name in group.members {
                    let bot = bots.iter().find(|bot| bot.name == name).ok_or_else(|| RpcError::invalid("Group member no longer exists; the prompt remains parked"))?;
                    members.push((name, bot.display_name.clone()));
                }
                let pending = next.receipts.iter().filter(|receipt| receipt.status != "terminal").count();
                if pending + members.len() - 1 > 51 { return Err(RpcError::new(4001, "queue_full", "Group round exceeds the queue limit; the prompt remains parked")); }
                if next.receipts.iter().skip(index + 1).any(|receipt| receipt.status == "terminal") {
                    return Err(RpcError::unsupported("Cannot expand this legacy group prompt without changing completed receipts; the prompt remains parked"));
                }
                let (name, display) = members.remove(0);
                root.group = Some(GroupMember { round: root.id.clone(), name, display, title: summary.title.clone(), first: true });
                for (offset, (name, display)) in members.into_iter().enumerate() {
                    let mut child = root.clone();
                    child.id = new_id();
                    child.input_id = Some(format!("group-child:{}:legacy-{}", root.id, offset + 1));
                    child.text = format!("\u{2063}{display}\u{2063}@{display} — your turn. Reply to the group's last message in your own voice; the earlier replies above are from the other members.");
                    child.original_text_digest = None;
                    child.rewound_attachments_digest = None;
                    child.attachments.clear();
                    child.group = Some(GroupMember { round: root.id.clone(), name, display, title: summary.title.clone(), first: false });
                    children.push(child);
                }
            }
            next.receipts[index] = root.clone();
            let expanded = !children.is_empty();
            for (offset, child) in children.into_iter().enumerate() { next.receipts.insert(index + 1 + offset, child); }
            // Pending positions may shift; completed receipt sequences stay fixed.
            if expanded {
                let mut sequence = root.sequence;
                for receipt in next.receipts.iter_mut().skip(index + 1) { sequence += 1; receipt.sequence = sequence; }
            }
            let result = root.value(&self.profile_id, &sid, self.authority_epoch, false);
            if peer.member.is_some() {
                let actions: &[&str] = if root.attachments.is_empty() {
                    &["resume_parked_turn", "use_session"]
                } else {
                    &["resume_parked_turn", "use_session", "attach_files"]
                };
                self.member_session_publication(peer.member, &summary, actions, || {
                    next.persist(&session.writer, None).map_err(RpcError::internal)
                })?;
            } else {
                self.publish_member_turn(root.member_turn.as_ref(), || next.persist(&session.writer, None))
                    .map_err(|_| teams::denied())?.map_err(RpcError::internal)?;
            }
            view.authority = next;
            view.revision += 1;
            result
        };
        self.start_next(session.clone()).map_err(RpcError::internal)?;
        self.emit(&session, "session.info", self.info(&session));
        Ok(result)
    }

    pub(super) async fn resolve_unknown(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported(
                "Resolving unknown work requires a native session",
            ));
        }
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        let sid = summary.id.clone();
        let id = required_string(params, "admission_id")?;
        let generation = params["execution_generation"]
            .as_u64()
            .ok_or_else(|| RpcError::invalid("execution_generation is required"))?;
        let result = {
            let mut view = lock(&session.view);
            if view.authority.route.hosted_room.is_some() {
                if !peer.local_native {
                    return Err(stale_route(&view));
                }
            } else {
                peer.check_native_route(&view)?;
            }
            let mut next = view.authority.clone();
            let route = &next.route;
            let receipt = next
                .receipts
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| RpcError::new(4004, "not_found", "No such admission"))?;
            if !route.matches_receipt(receipt) {
                return Err(stale_route(&view));
            }
            if receipt.generation != generation {
                return Err(RpcError::fenced(
                    "stale_generation",
                    "Admission generation has changed",
                    &view,
                ));
            }
            if receipt.status == "terminal"
                && receipt
                    .result
                    .as_ref()
                    .is_some_and(|v| v["unknown_execution"] == true)
            {
                return Ok(receipt.value(&self.profile_id, &sid, self.authority_epoch, true));
            }
            if receipt.status != "unknown" {
                return Err(RpcError::new(
                    4001,
                    "invalid_state",
                    "The admission is not unknown",
                ));
            }
            let mut engine = session.engine.try_lock().map_err(|_| RpcError::fenced("session_busy","Owner is still using the engine",&view))?;
            let mut history = engine.history().clone();
            if let Some(turn) = receipt.turn_index.and_then(|n| history.turns.get_mut(n))
                && turn.status == Status::Running
            {
                turn.status = Status::Interrupted;
            }
            receipt.status = "terminal".into();
            receipt.outcome = Some("interrupted".into());
            receipt.result = Some(
                json!({"status":"interrupted","unknown_execution":true,"text":"","partial":true}),
            );
            let result = receipt.value(&self.profile_id, &sid, self.authority_epoch, true);
            let round = receipt.group.as_ref().map(|group| group.round.clone());
            let occurrence = receipt.loop_occurrence.clone();
            if let Some(round) = round { next.cancel_group(&round); }
            if let Some(occurrence) = occurrence
                && let Some(state) = next.session_loop.as_mut()
            {
                state.settle(&occurrence, "unknown", "", None, chrono::Utc::now().timestamp_millis());
            }
            self.member_session_publication(peer.member, &summary, &["resolve_unknown_turn"], || {
                next.persist(&session.writer, Some(&history)).map_err(RpcError::internal)
            })?;
            engine.accept_committed_history(history.clone());
            view.history = history;
            view.authority = next;
            view.revision += 1;
            result
        };
        self.emit(&session, "session.info", self.info(&session));
        self.start_next(session).map_err(RpcError::internal)?;
        Ok(result)
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;

    #[test]
    fn queued_route_survives_a_model_edit_and_rejects_a_replaced_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            model: "current-model".into(),
            base_url: "http://127.0.0.1:12345/v1".into(),
            api_key: "first-fixture-key".into(),
            ..Default::default()
        };
        let mut receipt: Receipt = serde_json::from_value(json!({
            "id":"pending","input_id":"once","text":"work","attachments":[],
            "model":"admitted-model","options":GenerationOptions::default(),
            "sequence":1,"generation":0,"status":"queued","outcome":null,
            "result":null,"turn_index":null,"admitted_ns":1,
        })).unwrap();
        receipt.admitted_endpoint = Some(provider_catalog::ModelEndpoint::new(None, &config).unwrap());
        let restored: Receipt = serde_json::from_value(serde_json::to_value(&receipt).unwrap()).unwrap();
        assert_eq!(restored.bound_route(dir.path(), config.clone()).unwrap().config.model, "admitted-model");
        let mut changed = config.clone();
        changed.api_key = "different-fixture-key".into();
        assert!(restored.bound_route(dir.path(), changed).is_err());
        config.base_url = "http://127.0.0.1:23456/v1".into();
        assert!(restored.bound_route(dir.path(), config.clone()).is_err());

        receipt.admitted_endpoint = None;
        receipt.options.provider_group = Some("work".into());
        assert!(receipt.bound_route(dir.path(), config).is_err());
    }

    #[test]
    fn legacy_receipt_retry_identity_survives_edits() {
        let legacy = json!({"id":"a", "input_id":"once", "text":"original", "attachments":[],
            "model":"model", "options":GenerationOptions::default(), "sequence":1, "generation":0,
            "status":"queued", "outcome":null, "result":null, "turn_index":null, "admitted_ns":1});
        let mut receipt: Receipt = serde_json::from_value(legacy).unwrap();
        let original = receipt.clone();
        assert!(receipt.matches_submission(&original));
        let mut changed = original.clone();
        changed.text = "other".into();
        assert!(!receipt.matches_submission(&changed));
        changed = original.clone();
        changed.unattended = true;
        assert!(!receipt.matches_submission(&changed));
        changed = original.clone();
        changed.attachments.push(serde_json::from_value(json!({"name":"a", "digest":"abc", "media_type":"text/plain", "bytes":1})).unwrap());
        assert!(!receipt.matches_submission(&changed));
        receipt.replace_queued_text("first edit");
        receipt.replace_queued_text("second edit");
        let persisted = serde_json::to_value(&receipt).unwrap();
        let recovered: Receipt = serde_json::from_value(persisted).unwrap();
        assert!(recovered.matches_submission(&original));
        changed = original.clone();
        changed.text = "second edit".into();
        assert!(!recovered.matches_submission(&changed));
        changed = original.clone();
        changed.unattended = true;
        assert!(!recovered.matches_submission(&changed));
        changed = original.clone();
        changed.attachments.push(serde_json::from_value(json!({"name":"a", "digest":"abc", "media_type":"text/plain", "bytes":1})).unwrap());
        assert!(!recovered.matches_submission(&changed));
        let mut rewound = recovered;
        rewound.attachments = changed.attachments.clone();
        rewound.redact_rewound_payload().unwrap();
        assert!(rewound.text.is_empty() && rewound.attachments.is_empty());
        let rewound: Receipt = serde_json::from_value(serde_json::to_value(rewound).unwrap()).unwrap();
        assert!(rewound.matches_submission(&changed));
        assert!(!rewound.matches_submission(&original));
    }
    #[tokio::test]
    async fn selected_model_admission_is_fenced_and_retryable() {
        let requests = Arc::new(StdMutex::new(Vec::<Value>::new()));
        let captured = requests.clone();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().route("/v1/chat/completions", axum::routing::post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    lock(&captured).push(body);
                    ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
                }
            }))).await.unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(directory.path(), Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: format!("http://{address}/v1"), model: "first".into(), api_key: String::new(),
        })).await.unwrap();
        let peer = Peer { id: "settings-client".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
        let created = gateway.shared.create(&json!({"source":"gui"}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
        let sid = created["session_id"].as_str().unwrap();
        let session = gateway.shared.session(sid).await.unwrap_or_else(|e| panic!("{}", e.message));
        peer.subscribe(&session, sid);
        let before = gateway.shared.snapshot(&session, &peer, false);
        let changed = gateway.shared.mutate(&json!({"session_id":sid,"operation":"model","request_id":"select-second",
            "expected_revision":before["revision"],"expected_generation":before["execution_generation"],
            "payload":{"model":"second","generation_options":{"temperature":0.4,"reasoning_effort":"high"}}}), &peer, true)
            .await.unwrap_or_else(|e| panic!("{}", e.message));
        let mut prompt = json!({"session_id":sid,"text":"Use the selected settings.","submission_id":"selected-once",
            "expected_instance_id":gateway.shared.instance_id,"expected_revision":before["revision"],
            "expected_generation":before["execution_generation"]});
        let stale = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
        assert_eq!(stale.data["reason"], "revision_conflict");
        prompt["expected_revision"] = changed["revision"].clone();
        prompt["expected_instance_id"] = json!("another-owner");
        let stale = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
        assert_eq!(stale.data["reason"], "owner_changed");
        assert!(lock(&session.view).authority.receipts.is_empty());
        prompt["expected_instance_id"] = json!(gateway.shared.instance_id);
        let receipt = gateway.shared.submit(&prompt, &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
        }).await.unwrap();
        prompt["expected_instance_id"] = json!("previous-owner");
        gateway.shared.admission_paused.cancel();
        let retry = gateway.shared.submit(&prompt, &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(retry["admission_id"], receipt["admission_id"]);
        prompt["submission_id"] = json!("new-during-drain");
        let rejected = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
        assert_eq!(rejected.data["reason"], "owner_draining");
        assert_eq!(lock(&session.view).authority.receipts.len(), 1);
        assert_eq!(lock(&session.view).history.turns.len(), 1);
        {
            let sent = lock(&requests);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["model"], "second");
            assert_eq!(sent[0]["temperature"], 0.4);
            assert_eq!(sent[0]["reasoning_effort"], "high");
        }
        gateway.shutdown().await.unwrap(); server.abort();
    }
    #[tokio::test]
    async fn legacy_parked_group_expands_atomically_at_resume() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let library = Library::open(dir.path()).unwrap();
        let ada = library.create_bot("Ada", "", "", "").unwrap();
        let grace = library.create_bot("Grace", "", "", "").unwrap();
        let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
        let chat = library.group_chat(&group.id).unwrap();
        std::fs::write(chat.directory.join("queued-prompts.json"), serde_json::to_vec(&json!({"entries":[{"id":2,"text":"legacy","attachments":[]}],"in_flight":{"entry":{"id":1,"text":"uncertain","attachments":[]},"turn_index":0}})).unwrap()).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let session = gateway.shared.session(&chat.id).await.unwrap();
        let id = lock(&session.view).authority.receipts[1].id.clone();
        let peer = Peer { id: "legacy-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
        peer.subscribe(&session, &chat.id);
        library.delete_bot("grace").unwrap();
        // A group saved by an earlier version can still name a bot that is gone.
        let groups = dir.path().join("groups.json");
        let mut saved: Value = serde_json::from_slice(&std::fs::read(&groups).unwrap()).unwrap();
        saved["groups"][0]["members"] = json!(["ada", "grace"]);
        std::fs::write(&groups, serde_json::to_vec(&saved).unwrap()).unwrap();
        assert!(gateway.shared.resume_parked(&json!({"session_id":chat.id,"admission_id":id}), &peer).await.is_err());
        assert_eq!(lock(&session.view).authority.receipts[1].status, "parked");
        assert_eq!(lock(&session.view).authority.receipts.len(), 2);
        library.create_bot("Grace", "", "", "").unwrap();
        let result = gateway.shared.resume_parked(&json!({"session_id":chat.id,"admission_id":id}), &peer).await.unwrap();
        assert_eq!(result["admission_id"], id);
        {
            let view = lock(&session.view);
            assert_eq!(view.authority.receipts.len(), 3);
            assert_eq!(view.authority.receipts[0].status, "unknown");
            assert_eq!(view.authority.receipts[1].id, id);
            assert_eq!(view.authority.receipts[1].group.as_ref().unwrap().name, "ada");
            assert_eq!(view.authority.receipts[2].group.as_ref().unwrap().name, "grace");
            assert_eq!(view.authority.receipts[2].group.as_ref().unwrap().round, id);
            assert!(view.history.turns.is_empty());
        }
        drop(session);
        gateway.shutdown().await.unwrap();
    }
    #[tokio::test]
    async fn revoked_group_admission_publishes_its_parked_queue_state() {
        use reliquary_governance::{
            Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
            RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
        };

        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
        let mut config = GatewayConfig::new(home.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        });
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = &gateway.shared;
        let ada = shared.library.create_bot("Ada", "", "", "").unwrap();
        let grace = shared.library.create_bot("Grace", "", "", "").unwrap();
        let group = shared.library.create_group("Review", &[ada.name, grace.name]).unwrap();
        let chat = shared.library.group_chat(&group.id).unwrap();
        // Recover a real parked queue head so the member's round cannot start
        // until the owner removes the blocker after withdrawing the grant.
        fs::write(chat.directory.join("queued-prompts.json"),
            r#"{"entries":[{"id":1,"text":"blocked","attachments":[]}],"in_flight":null}"#).unwrap();
        let live = shared.session(&chat.id).await.unwrap();
        let owner = Peer {
            id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
            local_native: true, provider_admin: true, verified_identity: None, member: None,
            principal: None, allow_unattached: false,
        };
        owner.subscribe(&live, &chat.id);
        let before = shared.resume(&json!({"session_id":chat.id}), &owner).await.unwrap();
        let blocker = &before["pending"][0];
        assert_eq!(blocker["status"], "parked");

        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(), subject: "group-member-fixture".into(),
        };
        let catalog = shared.auth.teams.initialize(&identity.issuer,
            VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
        let recovery = catalog.trusted_recovery_actor().unwrap();
        let scope = teams::resource_scope(catalog.profile(), ScopeKind::Group, &group.id);
        let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
        let change = |changes| catalog.apply(&recovery, &PolicyMutation {
            request_id: RequestId::new(), expected_revision: catalog.revision().unwrap(), changes,
        }).unwrap();
        change(vec![
            PolicyChange::AddMember {
                member: assignment.member, source: MembershipSource::Teams, identity: identity.policy_binding(),
            },
            PolicyChange::SetScope {
                scope, definition: ScopeDefinition { name: group.name, kind: ScopeKind::Group, rels: Default::default() },
            },
            PolicyChange::CreateRole {
                role: assignment.role, definition: RoleDefinition {
                    name: "Group participant".into(), tier: 0, permissions: [Permission::Access].into(),
                    scopes: [scope].into(),
                },
            },
            PolicyChange::AssignRole(assignment),
            PolicyChange::SetTeamsEnabled(true),
        ]);
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let member = Peer {
            id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
            local_native: false, provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)), member: Some(actor),
            principal: None, allow_unattached: false,
        };
        shared.resume(&json!({"session_id":chat.id}), &member).await.unwrap();
        let queued = shared.submit(&json!({"session_id":chat.id,"text":"Scoped review","queued":true}), &member).await.unwrap();
        assert_eq!(queued["status"], "queued");
        let round = &queued["group_round_id"];
        change(vec![PolicyChange::RevokeAssignment(assignment)]);
        shared.interrupt(&json!({"session_id":chat.id,"admission_id":blocker["admission_id"]}), &owner, true).await.unwrap();

        let parked = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let frame: Value = serde_json::from_str(&owner.events.next().await).unwrap();
                let event = &frame["params"];
                if event["type"] == "session.info"
                    && event["payload"]["pending"][0]["admission_id"] == *round
                    && event["payload"]["pending"][0]["status"] == "parked"
                {
                    break event["payload"]["pending"][0].clone();
                }
            }
        }).await.unwrap();
        let snapshot = shared.resume(&json!({"session_id":chat.id,"group_round_id":round}), &owner).await.unwrap();
        assert_eq!(snapshot["running"], false);
        assert_eq!(snapshot["pending"], json!([parked]));
        assert_eq!(snapshot["group_round"]["status"], "parked");
        let saved = read_record(&chat.directory).unwrap();
        assert!(saved.history.turns.is_empty(), "withdrawn work wrote a transcript");
        let authority = saved.authority.unwrap();
        assert_eq!(authority.group_round(round.as_str().unwrap(), false).unwrap().status, "parked");
        drop(live);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn producer_result_is_committed_once_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let config = || Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
        let chat = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&chat.id).await.unwrap();
        let turn = hermes_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "scheduled".into(), model: "fixture".into(), entries: vec![hermes_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: hermes_engine::Status::Complete };
        assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
        assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
        assert_eq!(lock(&session.view).history.turns.len(), 1);
        drop(session);
        gateway.shutdown().await.unwrap();
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
        let session = gateway.shared.session(&chat.id).await.unwrap();
        assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
        assert_eq!(lock(&session.view).history.turns.len(), 1);
        let mut changed = turn; changed.prompt = "different".into();
        assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &changed, || Ok(())).is_err());
        drop(session);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn publishing_a_routine_result_never_waits_for_settings_under_the_view() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let chat = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&chat.id).await.unwrap();
        let turn = hermes_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "scheduled".into(), model: "fixture".into(), entries: vec![hermes_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: hermes_engine::Status::Complete };
        // A session read holds settings while waiting for view, so publication must not
        // need settings after it has taken view.
        let settings = lock(&session.settings);
        let shared = gateway.shared.clone();
        let live = session.clone();
        let (sent, wait) = std::sync::mpsc::channel();
        let (begun, running) = std::sync::mpsc::channel();
        let publish = std::thread::spawn(move || {
            let _ = begun.send(());
            let result = shared.try_publish_background_turn(&live, "run-1", &turn, || Ok(()));
            let _ = sent.send(result.is_ok());
        });
        running.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        // While publication waits for settings it must not hold the view: a session read
        // that already has settings would then block here and never release them.
        let view_is_free = session.view.try_lock().is_ok();
        drop(settings);
        let published = wait.recv_timeout(std::time::Duration::from_secs(5));
        publish.join().unwrap();
        assert!(view_is_free, "publication held the view while waiting for the settings lock");
        assert_eq!(published, Ok(true));
        assert_eq!(lock(&session.view).history.turns.len(), 1);
        drop(session);
        gateway.shutdown().await.unwrap();
    }
}
