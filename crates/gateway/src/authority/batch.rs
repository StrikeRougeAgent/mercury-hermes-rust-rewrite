//! Claim one authorized FIFO snapshot as one execution.
//!
//! Only the execution copy changes: each receipt keeps its own input, identity and
//! queue position until the claim starts the exact prefix together at one generation.
//! A change of sender, destination, model, provider binding or memory policy is a FIFO
//! boundary, so independent executions never share a turn.
use super::*;

/// One claimed execution: the head's execution copy and every claimed receipt, in FIFO order.
pub(crate) struct Claim {
    pub(crate) head: Receipt,
    pub(crate) members: Vec<Receipt>,
}

/// What makes two queued receipts part of the same execution.
#[derive(Clone, PartialEq)]
enum DrainKey {
    Prompt {
        route: u64,
        actor: EffectActor,
        workspace: Option<String>,
        model: String,
        options: String,
        endpoint: Option<String>,
        ordinary: bool,
        pinned: Option<bool>,
        governed: bool,
        login: bool,
        python: bool,
    },
    Result {
        route: u64,
        actor: EffectActor,
        workspace: Option<String>,
        model: String,
    },
}

impl Authority {
    /// Start every receipt in `plan` as one execution at the next generation.
    pub(super) fn start_execution(&mut self, plan: &[usize], turns: usize, authority_epoch: u64) -> Claim {
        self.generation += 1;
        let generation = self.generation;
        let admitted_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        for index in plan {
            let member = &mut self.receipts[*index];
            member.generation = generation;
            member.owner_epoch = Some(authority_epoch);
            member.status = "started".into();
            member.turn_index = Some(turns);
            if member.admitted_ns == 0 {
                member.admitted_ns = admitted_ns;
            }
        }
        let members: Vec<Receipt> = plan.iter().map(|index| self.receipts[*index].clone()).collect();
        let head = Self::execution_copy(&members);
        Claim { head, members }
    }

    /// The ordered indices the next claim starts: the head, then every compatible queued
    /// receipt before the first boundary.
    pub(super) fn drain_plan(&self, head_index: usize) -> Vec<usize> {
        let mut plan = vec![head_index];
        let Some(first) = Self::drain_key(&self.receipts[head_index]) else {
            return plan;
        };
        let mut prompt = matches!(first, DrainKey::Prompt { .. }).then(|| first.clone());
        let mut result = matches!(first, DrainKey::Result { .. }).then_some(first);
        let native = self.route.is_native();
        let mut text = self.receipts[head_index].text.len();
        let mut attachments = self.receipts[head_index].attachments.clone();
        for (index, member) in self.receipts.iter().enumerate().skip(head_index + 1) {
            // The route generation is part of the key, so a moved route already ends it.
            if member.status != "queued" {
                break;
            }
            let Some(key) = Self::drain_key(member) else { break };
            // A native reply needs its own delivery envelope, so only the local route
            // may mix user input with background results in one turn.
            match &key {
                DrainKey::Prompt { .. } => {
                    if prompt.as_ref().is_some_and(|first| first != &key) || (result.is_some() && !native) {
                        break;
                    }
                    prompt = Some(key.clone());
                }
                DrainKey::Result { .. } => {
                    if result.as_ref().is_some_and(|first| first != &key) || (prompt.is_some() && !native) {
                        break;
                    }
                    result = Some(key.clone());
                }
            }
            let joined = text.saturating_add(2).saturating_add(member.text.len());
            if joined > MAX_PROMPT_BYTES {
                break;
            }
            let mut combined = attachments.clone();
            combined.extend(member.attachments.iter().cloned());
            if mercury_engine::Attachment::validate_set(&combined).is_err() {
                break;
            }
            text = joined;
            attachments = combined;
            plan.push(index);
        }
        plan
    }

    /// The compatibility key of a queued receipt, or `None` when it is a boundary of its own.
    fn drain_key(receipt: &Receipt) -> Option<DrainKey> {
        if receipt.status != "queued"
            || receipt.peer_admission.is_some()
            || receipt.loop_occurrence.is_some()
            || receipt.channel.is_some()
            || receipt.group.is_some()
            || receipt.member_turn.is_some()
        {
            return None;
        }
        let actor = receipt.actor.clone()?;
        let route = receipt.route_generation;
        let workspace = receipt.workspace.clone();
        let model = receipt.model.clone();
        if matches!(actor, EffectActor::Producer { .. }) {
            // A scheduled run or a webhook delivery keeps its own execution: its provider
            // binding, delivery receipt and unattended policy belong to that run.
            let own_execution = receipt.input_id.as_deref().is_none_or(|id| id.starts_with("cron:") || id.starts_with("webhook:"));
            if receipt.model_route_pinned == Some(true) || own_execution {
                return None;
            }
            return Some(DrainKey::Result { route, actor, workspace, model });
        }
        Some(DrainKey::Prompt {
            route,
            actor,
            workspace,
            model,
            options: serde_json::to_string(&receipt.options).unwrap_or_default(),
            endpoint: receipt.admitted_endpoint.as_ref().and_then(|endpoint| serde_json::to_string(endpoint).ok()),
            ordinary: receipt.ordinary_chat,
            pinned: receipt.model_route_pinned,
            governed: receipt.governed_memory.is_some(),
            login: receipt.verified_login.is_some(),
            python: receipt.python_selection.is_some(),
        })
    }

    /// The copy the turn runs: the head's identity with the batch's ordered input.
    fn execution_copy(members: &[Receipt]) -> Receipt {
        let mut head = members[0].clone();
        head.text = Self::execution_text(members);
        head.attachments = members.iter().flat_map(|member| member.attachments.iter().cloned()).collect();
        head
    }

    fn execution_text(members: &[Receipt]) -> String {
        let mixed = members.iter().any(|member| member.unattended)
            && members.iter().any(|member| !member.unattended);
        members
            .iter()
            .filter(|member| !member.text.is_empty())
            .map(|member| {
                if mixed {
                    let label = if member.unattended {
                        "Internal notification, not user input"
                    } else {
                        "User message"
                    };
                    format!("[{label}]\n{}", member.text)
                } else {
                    member.text.clone()
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// Indices of the live members of `id`'s execution, in FIFO order.
    ///
    /// A grouped claim starts its head and siblings at one generation, and every verb
    /// moves them together, so the shared generation is the durable group key.
    pub(crate) fn execution_members(&self, id: &str) -> Vec<usize> {
        let Some(row) = self.receipts.iter().find(|receipt| receipt.id == id) else {
            return Vec::new();
        };
        if row.generation == 0 {
            return self.receipts.iter().position(|receipt| receipt.id == id).into_iter().collect();
        }
        let (generation, epoch) = (row.generation, row.owner_epoch);
        self.receipts
            .iter()
            .enumerate()
            .filter(|(_, member)| {
                member.generation == generation
                    && member.owner_epoch == epoch
                    && matches!(member.status.as_str(), "started" | "unknown")
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// The receipts a claim named, in their current queue order.
    pub(crate) fn member_indices(&self, ids: &[String]) -> Vec<usize> {
        self.receipts
            .iter()
            .enumerate()
            .filter(|(_, receipt)| ids.iter().any(|id| id == &receipt.id))
            .map(|(index, _)| index)
            .collect()
    }

    /// Park every named member after its publication was refused.
    pub(crate) fn park_members(&mut self, members: &[usize]) {
        for index in members {
            let member = &mut self.receipts[*index];
            member.status = "parked".into();
            member.turn_index = None;
        }
    }

    /// Interrupt every named member after a publication was refused mid-turn.
    pub(crate) fn interrupt_members(&mut self, members: &[usize], payload: &Value) {
        for index in members {
            let member = &mut self.receipts[*index];
            member.outcome = Some("interrupted".into());
            member.turn_index = None;
            member.committed_ns = None;
            member.capture = None;
            member.python_delivery = None;
            member.result = Some(payload.clone());
        }
    }

    /// Fence every named member after its turn could not be committed.
    pub(crate) fn mark_members_unknown(&mut self, members: &[usize]) {
        for index in members {
            self.receipts[*index].status = "unknown".into();
        }
    }

    /// Settle every member of the execution together: one turn, one outcome, one answer.
    pub(crate) fn settle_members(&mut self, members: &[usize], outcome: &str, payload: &Value, committed_ns: Option<i64>) {
        for index in members {
            let member = &mut self.receipts[*index];
            member.status = "terminal".into();
            member.outcome = Some(outcome.into());
            member.result = Some(payload.clone());
            if committed_ns.is_some() {
                member.committed_ns = committed_ns;
            }
        }
    }

    /// Fence every started member of `id`'s execution as unknown after a lost or unsaved turn.
    pub(crate) fn fence_execution_unknown(&mut self, id: &str, payload: &Value) {
        for index in self.execution_members(id) {
            let member = &mut self.receipts[index];
            member.status = "unknown".into();
            member.turn_index = None;
            member.result = Some(payload.clone());
        }
    }

    /// Resolve every unknown member of `id`'s execution, answering the requested receipt.
    ///
    /// `None` when `id` is not a live unknown member: the caller keeps its own refusal.
    pub(crate) fn resolve_unknown_execution(&mut self, id: &str) -> Option<Receipt> {
        let members = self.execution_members(id);
        if !members.iter().any(|index| self.receipts[*index].id == id && self.receipts[*index].status == "unknown") {
            return None;
        }
        let payload = json!({"status":"interrupted","unknown_execution":true,"text":"","partial":true});
        for index in members {
            let member = &mut self.receipts[index];
            if member.status != "unknown" {
                continue;
            }
            member.status = "terminal".into();
            member.outcome = Some("interrupted".into());
            member.result = Some(payload.clone());
        }
        self.receipts.iter().find(|receipt| receipt.id == id).cloned()
    }
}

#[cfg(test)]
#[path = "batch_tests.rs"]
mod tests;
