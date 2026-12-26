//! One opt-in, metered summary before the next interruption. The stored
//! candidate is auxiliary data. The transcript and its receipts stay authoritative.
use super::*;
use crate::{
    CancellationToken, Session, db,
    prompt_cache::Rates,
    settings::ProfileSettings,
    usage::{self, Usage},
};
use ring::hmac;
use serde::{Deserialize, Serialize};
use std::{io::Write, path::PathBuf};

mod storage;
#[cfg(test)]
mod tests;

const MAX_INPUT_BYTES: usize = 512 * 1024;
const MAX_OUTPUT_BYTES: usize = 8192;

fn rate(settings: &ProfileSettings, provider: &Provider) -> Option<Rates> {
    // Capture, dispatch, publication and reuse all pass through this check.
    // The gateway's session revision does not track saved routing edits.
    if !provider.can_prepare_summary()
        || settings.openrouter_provider_for(&provider.config().model)
            != provider.options().openrouter_provider
    {
        return None;
    }
    settings
        .prompt_cache_prices
        .iter()
        .find(|price| price.prepare_summary_budget_micros > 0 && price.matches(provider.config()))
        .cloned()
}

pub(crate) struct Plan {
    provider: Provider,
    budget: usize,
    price: Rates,
    redact: bool,
    seen: usize,
}

impl Plan {
    pub(crate) fn eligible_turn(unattended: bool, cancelled: bool, bot_chat: bool) -> bool {
        !unattended && !cancelled && !bot_chat
    }

    fn matches_route(original: &Provider, fresh: &Provider) -> bool {
        fresh.can_prepare_summary() && fresh.route_identity() == original.route_identity()
    }

    fn permits_request(&self, bytes: usize, tokens: usize, limit: u64) -> bool {
        if limit == 0 || !fits_input(bytes) || tokens.saturating_add(limit as usize) > self.budget {
            return false;
        }
        // Include framing, the highest prompt rate and the full output cap.
        let highest = self
            .price
            .input
            .max(self.price.cache_read)
            .max(self.price.write_5m);
        let upper =
            (highest * (bytes + 512) as f64 + self.price.output * limit as f64).ceil() as u64;
        upper <= self.price.prepare_summary_budget_micros
    }

    fn permits_result(&self, usage: Usage, limit: u64, micros: u64) -> bool {
        usage.output <= limit && micros <= self.price.prepare_summary_budget_micros
    }

    pub(crate) fn capture(
        plugin: Option<crate::prompt_cache::OptimizationPlugin>,
        provider: &Provider,
        settings: &ProfileSettings,
        usage: Usage,
        budget: usize,
        turn: usize,
    ) -> Option<Self> {
        // The foreground turn already determined the real route and budget.
        // No speculative catalog lookup, login or fallback.
        if turn == 0 || budget == usize::MAX || budget == 0 {
            return None;
        }
        let price = rate(settings, provider)?;
        if !(plugin?.prepare_summary)(usage.prompt().saturating_add(usage.output), budget as u64) {
            return None;
        }
        let fresh =
            Provider::new_with_options(provider.config().clone(), provider.options().clone())
                .ok()?;
        if !Self::matches_route(provider, &fresh) {
            return None;
        }
        Some(Self {
            provider: fresh,
            budget,
            price,
            redact: settings.redact_secrets,
            seen: turn.checked_add(1)?,
        })
    }
}

/// Held until the gateway has durably committed a normal operator turn.
pub struct SummaryPreparation {
    plan: Plan,
    session: PathBuf,
    previous: Option<Summary>,
}

impl Session {
    pub fn take_summary_preparation(&mut self) -> Option<SummaryPreparation> {
        let plan = *self.summary_plan.take()?;
        let (root, id) = db::place(&self.directory);
        if root != self.profile_root
            || !id.starts_with("sessions/")
            || self.history.turns.len() != plan.seen
            || self.history.turns.last()?.status != Status::Complete
        {
            return None;
        }
        Some(SummaryPreparation {
            plan,
            session: self.directory.clone(),
            previous: self.history.active_summary().cloned(),
        })
    }
}

struct Request {
    ticket: Vec<u8>,
    messages: Vec<Value>,
    limit: u64,
    through: usize,
    covered: usize,
    history: History,
}

impl SummaryPreparation {
    fn build(&self) -> Result<Option<Request>> {
        let plan = &self.plan;
        let Some(latest) = plan.seen.checked_sub(1) else {
            return Ok(None);
        };
        let history = crate::read_history(&self.session)?;
        if history.turns.len() != plan.seen
            || history.active_summary() != self.previous.as_ref()
            || history
                .turns
                .last()
                .is_none_or(|turn| turn.status != Status::Complete)
        {
            return Ok(None);
        }
        let already = self.previous.as_ref().map_or(0, |s| s.through);
        let through = fold_through(&history, latest, (plan.budget as f64 * KEEP) as usize);
        if through <= already {
            return Ok(None);
        }
        let mut piece = String::new();
        for turn in &history.turns[already..through] {
            piece.push_str(&describe(turn, &self.session)?);
            piece.push('\n');
            if !fits_input(piece.len()) {
                return Ok(None);
            }
        }
        let previous = self.previous.as_ref().map_or("", |s| s.text.as_str());
        let messages = summary_messages(previous, &piece, plan.redact);
        let bytes = serde_json::to_vec(&messages)?.len();
        let limit = plan
            .provider
            .options()
            .max_output_tokens
            .unwrap_or(1024)
            .min(1024) as u64;
        if !plan.permits_request(bytes, estimate(&messages, &[]), limit) {
            return Ok(None);
        }
        let covered = covered_tokens(&history, already, through);
        if covered < 2 {
            return Ok(None);
        }
        let Some(ticket) = storage::claim(&self.session, plan.seen)? else {
            return Ok(None);
        };
        Ok(Some(Request {
            ticket,
            messages,
            limit,
            through,
            covered,
            history,
        }))
    }

    fn current(&self) -> bool {
        let (root, _) = db::place(&self.session);
        ProfileSettings::load(&root).is_ok_and(|settings| {
            settings.redact_secrets == self.plan.redact
                && rate(&settings, &self.plan.provider).as_ref() == Some(&self.plan.price)
        })
    }

    /// Start only when both the caller and the on-disk policy still authorize
    /// this exact route. Account for a metered reply even if it became stale.
    pub async fn run(
        self,
        cancel: CancellationToken,
        authorized: impl Fn(&Config) -> bool,
    ) -> Result<bool> {
        if cancel.is_cancelled() || !authorized(self.plan.provider.config()) {
            return Ok(false);
        }
        let (job, request) = tokio::task::spawn_blocking(move || {
            let request = if self.current() {
                self.build()
            } else {
                Ok(None)
            };
            (self, request)
        })
        .await?;
        let Some(request) = request? else {
            return Ok(false);
        };
        let plan = &job.plan;
        let provider = &plan.provider;
        if !authorized(provider.config()) || !job.current() {
            return Ok(false);
        }
        let (text, output) = tokio::select! {
            biased;
            _=cancel.cancelled()=>return Ok(false),
            result=provider.prepare_summary(&request.messages,request.limit)=>result?,
        };
        let Some(usage) = output.usage else {
            return Ok(false);
        };
        let micros = plan.price.cost(usage);
        let identity = inference::effective_identity(provider);
        usage::append(
            &job.session,
            &usage::Record {
                at_ms: chrono::Utc::now().timestamp_millis(),
                turn: plan.seen - 1,
                model: identity.model,
                route: identity.provider,
                cache_ttl: None,
                keep_alive: false,
                prepared_summary_micros: Some(micros),
                usage,
            },
        )?;
        if cancel.is_cancelled()
            || !authorized(provider.config())
            || !job.current()
            || !output.calls.is_empty()
            || !plan.permits_result(usage, request.limit, micros)
            || !smaller(&text, request.covered)
        {
            return Ok(false);
        }
        let mut candidate = Candidate {
            seen: plan.seen,
            through: request.through,
            text: text.trim().to_owned(),
            proof: [0; 32],
        };
        candidate.proof = candidate.sign(
            &request.history,
            provider,
            &plan.price,
            plan.redact,
            &job.session,
        )?;
        storage::publish(&job.session, &request.ticket, &candidate)
    }
}

fn covered_tokens(history: &History, already: usize, through: usize) -> usize {
    history
        .active_summary()
        .map_or(0, |s| s.text.len().div_ceil(4))
        + history.turns[already..through]
            .iter()
            .map(turn_tokens)
            .sum::<usize>()
}

fn fits_input(bytes: usize) -> bool {
    bytes <= MAX_INPUT_BYTES
}

fn smaller(text: &str, covered: usize) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_OUTPUT_BYTES && text.len().div_ceil(4) < covered
}

#[derive(Serialize, Deserialize)]
struct Candidate {
    seen: usize,
    through: usize,
    text: String,
    proof: [u8; 32],
}

// Stream the original values into the signature, including tool call IDs,
// results, attachment digests and previous summary. Never persist credentials.
struct Signer(hmac::Context);
impl Write for Signer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Candidate {
    fn valid_range(&self, turns: usize, running: usize, already: usize) -> bool {
        self.seen <= turns
            && self.through < self.seen
            && self.through <= running
            && self.through > already
    }

    fn sign(
        &self,
        history: &History,
        provider: &Provider,
        price: &Rates,
        redact: bool,
        session: &Path,
    ) -> Result<[u8; 32]> {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &provider.route_identity());
        let mut signer = Signer(hmac::Context::with_key(&key));
        serde_json::to_writer(
            &mut signer,
            &(
                "prepared-v1",
                session.as_os_str().as_encoded_bytes(),
                price,
                redact,
                self.through,
                history.active_summary(),
                &history.turns[..self.seen],
                &self.text,
            ),
        )?;
        Ok(signer.0.sign().as_ref().try_into().expect("SHA-256"))
    }

    fn apply(
        self,
        history: &mut History,
        running: usize,
        provider: &Provider,
        budget: usize,
        redact: bool,
        session: &Path,
    ) -> Result<bool> {
        let already = history.active_summary().map_or(0, |s| s.through);
        if !self.valid_range(history.turns.len(), running, already)
            || !smaller(&self.text, covered_tokens(history, already, self.through))
        {
            return Ok(false);
        }
        let (root, _) = db::place(session);
        let settings = ProfileSettings::load(&root)?;
        let Some(price) = rate(&settings, provider) else {
            return Ok(false);
        };
        if settings.redact_secrets != redact
            || self.sign(history, provider, &price, redact, session)? != self.proof
        {
            return Ok(false);
        }
        if history
            .turns
            .get(running)
            .is_some_and(|t| t.status == Status::Running)
        {
            let tail: usize = history.turns[self.through..].iter().map(turn_tokens).sum();
            if tail.saturating_add(self.text.len().div_ceil(4)) > budget {
                return Ok(false);
            }
        }
        let compressions = history
            .active_summary()
            .map_or(1, |s| s.compressions.max(1).saturating_add(1));
        history.summary = Some(Summary {
            through: self.through,
            text: self.text,
            compressions,
        });
        Ok(true)
    }
}

pub(super) fn reuse(
    history: &mut History,
    running: usize,
    provider: &Provider,
    budget: usize,
    redact: bool,
    session: &Path,
) -> bool {
    let Ok(Some(candidate)) = storage::read(session) else {
        return false;
    };
    candidate
        .apply(history, running, provider, budget, redact, session)
        .unwrap_or(false)
}

/// Retire pending work when a chat changes its selected provider or model.
pub fn discard_prepared_summary(session: &Path) -> Result<()> {
    storage::invalidate(session)
}
