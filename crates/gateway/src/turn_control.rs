use super::*;

impl Shared {
    pub(super) async fn control_http_run(
        &self,
        session_id: &str,
        admission_id: &str,
        prompt_id: &str,
        generation: u64,
        response: &messaging::Response,
        settler: &EffectActor,
    ) -> RpcResult {
        if !matches!(
            response,
            messaging::Response::Approve
                | messaging::Response::Deny
                | messaging::Response::Clarify(_)
        ) {
            return Err(RpcError::invalid(
                "Only the offered once and deny choices are supported",
            ));
        }
        let session = self.session(session_id).await?;
        let _settlement = self.admitted_operations.token();
        let mut view = lock(&session.view);
        if !view.authority.receipts.iter().any(|receipt| receipt.id == admission_id) {
            return Err(RpcError::new(4004, "not_found", "Admission is not retained"));
        }
        // The queued successor can become active as soon as this lock is released.
        Self::check_generation(&view, generation)?;
        if view.current_admission.as_deref() != Some(admission_id) {
            return Err(RpcError::fenced(
                "stale_generation",
                "This control belongs to a different turn",
                &view,
            ));
        }
        self.answer_prompt_locked(&session, session_id, &mut view, prompt_id, response, settler, || Ok(()))
    }

    pub(super) async fn native_turn_control(
        &self,
        method: &str,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported(
                "This turn control requires the native gateway protocol",
            ));
        }
        let session = self.attached(params, peer).await?;
        if method == "prompt.replace_queued" {
            return self.replace_queued_scoped(
                &session, Some(peer),
                required_string(params, "admission_id")?,
                required_string(params, "text")?,
            );
        }
        let generation = params["execution_generation"]
            .as_u64()
            .ok_or_else(|| RpcError::invalid("execution_generation is required"))?;
        match method {
            "clarify.respond" => self.answer_prompt_checked(
                &session,
                required_string(params, "request_id")?,
                generation,
                &messaging::Response::Clarify(required_string(params, "answer")?.into()),
                Some(peer),
                &peer.effect_actor(),
                || Ok(()),
            ),
            "session.steer" | "session.redirect" => self.correct_turn_scoped(
                &session, Some(peer),
                generation,
                required_string(params, "text")?,
                method == "session.redirect",
                optional_string(params, "request_id")?,
            ),
            _ => Err(RpcError::unsupported("Unknown turn control")),
        }
    }

    pub(super) fn stop_active_turn(
        session: &LiveSession,
        view: &mut View,
        park: bool,
    ) -> Result<(), RpcError> {
        if park
            && view.running
            && view
                .authority
                .receipts
                .iter()
                .any(|receipt| receipt.status == "queued")
        {
            let mut next = view.authority.clone();
            next.park_queued();
            next.persist(&session.writer, None)
                .map_err(RpcError::internal)?;
            view.authority = next;
            view.revision += 1;
        }
        if let Some(cancel) = &view.cancel {
            cancel.cancel();
        }
        Ok(())
    }

    pub(super) fn interrupt_generation(&self, session: &LiveSession, generation: u64) -> RpcResult {
        let mut view = lock(&session.view);
        Self::check_generation(&view, generation)?;
        Self::stop_active_turn(session, &mut view, false)?;
        Ok(json!({"status":"interrupting"}))
    }

    pub(super) fn correct_turn(
        &self,
        session: &LiveSession,
        generation: u64,
        text: &str,
        redirect: bool,
        id: Option<&str>,
    ) -> RpcResult {
        self.correct_turn_scoped(session, None, generation, text, redirect, id)
    }

    fn correct_turn_scoped(
        &self, session: &LiveSession, peer: Option<&Peer>, generation: u64,
        text: &str, redirect: bool, id: Option<&str>,
    ) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a correction within the prompt limit",
            ));
        }
        let mut view = lock(&session.view);
        if let Some(peer) = peer { peer.check_native_route(&view)?; }
        Self::check_generation(&view, generation)?;
        if view.authority.route.peer.is_some() {
            return Err(RpcError::new(4001, "stale_route", "Chat corrections require the native route"));
        }
        let result = json!({"status":"accepted","execution_generation":generation});
        let receipt = if let Some(id) = id {
            if id.is_empty() || id.len() > 256 {
                return Err(RpcError::invalid(
                    "Correction identity must contain 1-256 bytes",
                ));
            }
            let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
            hash.update(&[u8::from(redirect)]);
            hash.update(text.as_bytes());
            let digest = hash.finish();
            if let Some((_, old)) = view.correction_receipts.iter().find(|(key, _)| key == id) {
                return if old.as_ref() == digest.as_ref() {
                    Ok(result)
                } else {
                    Err(RpcError::invalid("Correction identity was reused"))
                };
            }
            Some((id.to_owned(), digest))
        } else {
            None
        };
        let sender = view
            .corrections
            .as_ref()
            .map(|(sender, _)| sender)
            .ok_or_else(|| RpcError::invalid("The turn is no longer accepting corrections"))?;
        let correction = if redirect {
            hermes_engine::TurnCorrection::Redirect(text.to_owned())
        } else {
            hermes_engine::TurnCorrection::Steer(text.to_owned())
        };
        sender.try_send(correction).map_err(|_| {
            RpcError::new(
                4001,
                "correction_unavailable",
                "The turn cannot accept another correction yet",
            )
        })?;
        if let Some(receipt) = receipt {
            view.correction_receipts.push_back(receipt);
            if view.correction_receipts.len() > 256 {
                view.correction_receipts.pop_front();
            }
        }
        Ok(result)
    }

    pub(super) fn replace_queued(
        &self,
        session: &LiveSession,
        admission: &str,
        text: &str,
    ) -> RpcResult {
        self.replace_queued_scoped(session, None, admission, text)
    }

    fn replace_queued_scoped(
        &self, session: &LiveSession, peer: Option<&Peer>, admission: &str, text: &str,
    ) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter replacement text within the prompt limit",
            ));
        }
        let sid = lock(&session.summary).id.clone();
        let result = {
            let mut view = lock(&session.view);
            if let Some(peer) = peer { peer.check_native_route(&view)?; }
            let mut next = view.authority.clone();
            let receipt = next
                .receipts
                .iter_mut()
                .find(|receipt| receipt.id == admission)
                .ok_or_else(|| RpcError::new(4004, "not_found", "No such admission"))?;
            if receipt.peer_admission.is_some() {
                return Err(RpcError::new(4001, "stale_route", "Peer request text is fixed by its admission"));
            }
            if receipt.loop_occurrence.is_some() {
                return Err(RpcError::new(
                    4001,
                    "loop_managed",
                    "Replace the loop definition to change a scheduled wakeup",
                ));
            }
            if !matches!(receipt.status.as_str(), "queued" | "parked") || receipt.group.is_some() {
                return Err(RpcError::fenced(
                    "already_claimed",
                    "Only queued single-session work can be edited",
                    &view,
                ));
            }
            receipt.replace_queued_text(text);
            let result = receipt.value(&self.profile_id, &sid, self.authority_epoch, false);
            next.persist(&session.writer, None)
                .map_err(RpcError::internal)?;
            view.authority = next;
            view.clear_claim_failure_for(admission);
            view.revision += 1;
            result
        };
        self.emit(session, "session.info", self.info(session));
        Ok(result)
    }

    pub(super) fn answer_prompt_checked(
        &self,
        session: &LiveSession,
        request: &str,
        generation: u64,
        response: &messaging::Response,
        peer: Option<&Peer>,
        settler: &EffectActor,
        before: impl FnOnce() -> Result<(), RpcError>,
    ) -> RpcResult {
        let id = lock(&session.summary).id.clone();
        let mut view = lock(&session.view);
        if let Some(peer) = peer {
            peer.check_native_route(&view)?;
        }
        Self::check_generation(&view, generation)?;
        self.answer_prompt_locked(session, &id, &mut view, request, response, settler, before)
    }

    fn answer_prompt_locked(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        request: &str,
        response: &messaging::Response,
        settler: &EffectActor,
        before: impl FnOnce() -> Result<(), RpcError>,
    ) -> RpcResult {
        let live = match response {
            messaging::Response::Clarify(answer) => {
                if answer.trim().is_empty() || answer.len() > MAX_PROMPT_BYTES {
                    return Err(RpcError::invalid(
                        "Enter a clarification answer within the prompt limit",
                    ));
                }
                let now = chrono::Utc::now().timestamp_millis();
                view.clarifications
                    .get(request)
                    .is_some_and(|ask| !ask.answer.is_closed() && ask.expires_ms > now)
            }
            _ => view.approvals.get(request).is_some_and(Approval::tool_is_live),
        };
        if !live {
            return Err(RpcError::new(
                4001,
                "prompt_stale",
                "This prompt is no longer waiting",
            ));
        }
        before()?;
        let settled = match response {
            messaging::Response::Clarify(answer) => {
                let settled = view.clarifications
                    .remove(request)
                    .is_some_and(|ask| ask.answer.try_send(answer.clone()).is_ok());
                if settled {
                    self.emit_locked(
                        session, id, view, "clarify.settled",
                        json!({"request_id":request,"prompt_id":request,"status":"resolved"}),
                    );
                }
                settled
            }
            _ => self.answer_tool_approval(
                session, id, view, request, !matches!(response, messaging::Response::Deny), settler,
            )?,
        };
        if !settled {
            return Err(RpcError::new(
                4001,
                "prompt_stale",
                "This prompt is no longer waiting",
            ));
        }
        Ok(json!({"status":"resolved"}))
    }

    /// Settle a live tool approval. The caller must speak for the actor, profile,
    /// session and generation that asked for the tool, or the approval stays
    /// pending and the tool never runs.
    pub(super) fn answer_tool_approval(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        request: &str,
        approve: bool,
        settler: &EffectActor,
    ) -> Result<bool, RpcError> {
        let Some(live) = view.approvals.get(request).filter(|approval| approval.tool_is_live()) else {
            return Ok(false);
        };
        match &live.identity {
            Some(identity) => identity
                .admit_settlement(settler, &self.profile_id, id, view.generation)
                .map_err(|refusal| refusal_error(refusal, view))?,
            // An approval recorded before the identity existed is settled by an operator only.
            None if !matches!(settler, EffectActor::Operator { .. }) => {
                return Err(refusal_error(Refusal::ReadOnly, view));
            }
            None => {}
        }
        if let Some(Approval { action: ApprovalAction::Tool(answer), timeout, .. }) =
            view.approvals.remove(request)
        {
            timeout.cancel();
            if answer.try_send(approve).is_ok() {
                self.emit_locked(
                    session, id, view, "approval.settled",
                    json!({"request_id":request,"prompt_id":request,"status":"resolved"}),
                );
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn check_generation(view: &View, generation: u64) -> Result<(), RpcError> {
        if !view.running || view.generation != generation {
            return Err(RpcError::fenced(
                "stale_generation",
                "This control belongs to a different turn",
                view,
            ));
        }
        Ok(())
    }
}

/// Turn a settlement refusal into the error the refusing client is told. The
/// reason is stable and the message never repeats an account, a path or a key.
fn refusal_error(refusal: Refusal, view: &View) -> RpcError {
    match refusal {
        Refusal::StaleGeneration => RpcError::fenced(refusal.reason(), refusal.message(), view),
        _ => RpcError::new(4403, refusal.reason(), refusal.message()),
    }
}
