//! Scan durable queues on a worker before admitting recovered work on the gateway runtime.
use super::*;

impl Shared {
    pub(crate) async fn recover_queued(self: &Arc<Self>) -> Result<()> {
        for (id, inspection) in inspect_queues(self.library.clone(), self.hosted_rooms).await? {
            let result = match inspection {
                Ok(false) => continue,
                Ok(true) => match self.session(&id).await {
                    Ok(session) => self.start_next(session),
                    Err(error) => Err(anyhow::anyhow!(error.message)),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.readiness.record_degradation(
                    "storage",
                    "session_recovery_failed",
                    "Review the saved sessions that could not be recovered.",
                );
                eprintln!("Skipped the queue of conversation {id}: {error:#}");
            }
        }
        Ok(())
    }
}

async fn inspect_queues(
    library: Library,
    hosted_rooms: bool,
) -> Result<Vec<(String, Result<bool>)>> {
    tokio::task::spawn_blocking(move || {
        Ok(library
            .authority_sessions()?
            .into_iter()
            .map(|summary| {
                let queued = needs_recovery(&summary.directory, hosted_rooms);
                (summary.id, queued)
            })
            .collect())
    })
    .await?
}

fn needs_recovery(directory: &Path, hosted_rooms: bool) -> Result<bool> {
    let settings = Settings::read(directory)?;
    if settings.channel_route.is_some() || settings.is_telegram_session() {
        return Ok(false);
    }
    let (_, authority) = mercury_engine::read_conversation(directory)?;
    let Some(authority) = authority
        .map(serde_json::from_value::<Authority>)
        .transpose()?
    else {
        return Ok(false);
    };
    let Some(head) = authority
        .receipts
        .iter()
        .find(|receipt| receipt.status != "terminal")
    else {
        return Ok(false);
    };
    if authority
        .route
        .check_hosted_execution(hosted_rooms)
        .is_err()
    {
        return Ok(true);
    }
    if head.status != "queued" {
        return Ok(false);
    }
    ensure!(
        authority.route.matches_receipt(head),
        "Queued admission belongs to an obsolete session route"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_contention_during_recovery_yields_the_gateway_thread() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.path().join("library.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let yielded = wait.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            drop(lock);
            yielded
        });
        let (rows, _) = tokio::join!(biased; inspect_queues(library, false), async { let _ = release.send(()); });
        assert!(
            holder.join().unwrap(),
            "the scan blocked the only runtime thread"
        );
        assert!(rows.unwrap().is_empty());
    }
}

// Delegated background submissions. A member's answer arrives over a Teams ticket, so the
// receipt records the member and the verified account that ticket proved; the claim
// resolves that permission again before the text runs.
impl Shared {
    pub(crate) async fn submit_background_rpc(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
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
        let session = self.attached(params, peer).await?;
        if text.is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a message or a staged attachment within the prompt limit",
            ));
        }
        let submission_id = optional_string(params, "submission_id")?
            .or(optional_string(params, "input_id")?)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("bg_{}", &new_id()[..6]));
        if submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid(
                "submission identity must contain 1-256 bytes",
            ));
        }
        let (input_id, submitter) = if let Some(actor) = peer.member {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["use_session"])?;
            // The member is taken from the ticket that admitted this socket, never from
            // the submission ID the client sends, and the claim rechecks it.
            let identity = peer
                .verified_identity
                .as_ref()
                .ok_or_else(|| RpcError::new(4001, "untrusted_submitter", "A member submission needs a verified sign-in"))?
                .identity()
                .clone();
            (
                format!("teams:{}:{submission_id}", actor.member()),
                Some(Submitter { member: actor.member().to_string(), identity }),
            )
        } else {
            (submission_id.clone(), None)
        };
        let receipt = self
            .submit_background(session, text, input_id, false, None, submitter)
            .await?;
        let mut result = if peer.canonical {
            receipt
        } else {
            json!({"status":"streaming","admission_id":receipt["admission_id"]})
        };
        result["task_id"] = json!(submission_id);
        Ok(result)
    }

    pub(crate) async fn submit_background(self: &Arc<Self>, session: Arc<LiveSession>, text: String, submission_id: String, unattended: bool, scheduled_route: Option<&provider_catalog::Selection>, submitter: Option<Submitter>) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES || submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid("Invalid background submission"));
        }
        let origin = AdmissionOrigin::Background { unattended, scheduled_route, submitter };
        self.admit(session, text, Vec::new(), Some(submission_id), true, false, origin, None).await
    }

    /// Whether a submission's trusted submitter still holds this conversation.
    ///
    /// A receipt without a recorded submitter was admitted by this profile's own operator
    /// or producer and keeps its claim; a member's receipt is resolved again against the
    /// current policy, so a revoked member never runs their text.
    pub(super) fn submitter_admits(&self, summary: &SessionSummary, receipt: &Receipt) -> bool {
        let Some(submitter) = receipt.submitter.as_ref() else {
            return true;
        };
        let Some(actor) = self.auth.teams.admit(&submitter.identity.policy_binding()) else {
            return false;
        };
        actor.member().to_string() == submitter.member
            && self.authorize_member_session(&actor, summary, &["use_session"]).is_ok()
    }

    /// Settle queued background work whose submitter lost this conversation, so the
    /// queue advances to the next sender instead of running text for a lost actor.
    pub(super) fn settle_unadmitted_queue(&self, session: &LiveSession, view: &mut View) -> Result<()> {
        let summary = lock(&session.summary).clone();
        let mut next = view.authority.clone();
        if next.refuse_unadmitted_submitters(&|receipt| self.submitter_admits(&summary, receipt)) {
            next.persist(&session.writer, None)?;
            view.authority = next;
            view.revision += 1;
        }
        Ok(())
    }
}
