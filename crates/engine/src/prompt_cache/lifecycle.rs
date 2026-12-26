//! The owner keeps a bounded, in-memory copy of the last marked request only
//! for a priced, explicitly enabled route. A restart never replays old prompts.
use super::Tier;
use crate::{
    Config, ProviderKind, Session,
    credentials::scope_for,
    models::GenerationOptions,
    provider::Provider,
    settings::ProfileSettings,
    usage::{self, Usage},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

const MAX_BODY: usize = 1024 * 1024;

/// All prices are USD per million tokens. No universal vendor price is assumed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rates {
    pub base_url: String,
    pub model: String,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub write_5m: f64,
    pub write_1h: Option<f64>,
    #[serde(default)]
    pub allow_keep_alive: bool,
    /// Opt-in estimate ceiling for one prepared summary, in millionths of
    /// a US dollar. Zero disables background summary requests.
    #[serde(default)]
    pub prepare_summary_budget_micros: u64,
}

impl Rates {
    /// Whether Mercury may maintain a cache at this price. Named gateways manage their own.
    pub(crate) fn matches(&self, config: &Config) -> bool {
        config.kind == ProviderKind::Auto && self.names(config)
    }

    /// Whether this entry prices exactly this endpoint and model.
    pub(crate) fn names(&self, config: &Config) -> bool {
        config.model.trim() == self.model
            && scope_for(&config.base_url, config.kind).is_ok_and(|scope| scope == self.base_url)
    }

    /// Price per million tokens is numerically equal to microdollars per token.
    pub(crate) fn cost(&self, usage: Usage) -> u64 {
        (usage.input as f64 * self.input
            + usage.output as f64 * self.output
            + usage.cache_read as f64 * self.cache_read
            + usage.cache_write as f64 * self.write_5m)
            .ceil() as u64
    }

    fn write(&self, tier: Tier) -> Option<f64> {
        match tier {
            Tier::FiveMinutes => Some(self.write_5m),
            Tier::OneHour => self.write_1h,
        }
    }
}

pub(crate) fn validate(rates: &[Rates]) -> Result<()> {
    ensure!(rates.len() <= 32, "Set at most 32 cache prices");
    let mut seen = HashSet::new();
    for rate in rates {
        ensure!(rate.prepare_summary_budget_micros <= 10_000_000, "Invalid prepared summary budget");
        ensure!(
            rate.base_url == scope_for(&rate.base_url, ProviderKind::Auto)?
                && !rate.model.trim().is_empty()
                && rate.model.trim() == rate.model
                && rate.model.len() <= 256
                && seen.insert((&rate.base_url, &rate.model)),
            "Use one price per canonical provider URL and model"
        );
        ensure!(
            [rate.input, rate.output, rate.cache_read, rate.write_5m]
                .into_iter()
                .chain(rate.write_1h)
                .all(|n| n.is_finite() && (0.0..=1_000_000.0).contains(&n)),
            "Invalid token price"
        );
    }
    Ok(())
}

impl Tier {
    pub fn lifetime_ms(self) -> i64 {
        match self {
            Tier::FiveMinutes => 300_000,
            Tier::OneHour => 3_600_000,
        }
    }

    pub(crate) fn supported(self, config: &Config, rates: &[Rates]) -> Self {
        if self == Tier::OneHour
            && rates
                .iter()
                .any(|r| r.matches(config) && r.write_1h.is_none())
        {
            return Tier::FiveMinutes;
        }
        self
    }
}

pub(crate) struct Clock {
    identity: [u8; 32],
    routing: Option<Value>,
    redact: bool,
    tier: Tier,
    at_ms: i64,
    turn: usize,
    usage: Usage,
    replay: Option<Vec<u8>>,
}

struct Limit(Vec<u8>);

impl std::io::Write for Limit {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) > MAX_BODY {
            return Err(std::io::Error::other("Replay limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Clock {
    fn matches(&self, provider: &Provider, settings: &ProfileSettings) -> bool {
        // Gateway session options omit the routing rule that the foreground
        // turn applied to its own copy. Check both sources before replay.
        self.identity == provider.route_identity()
            && self.redact == settings.redact_secrets
            && self.routing == settings.openrouter_provider_for(&provider.config().model)
            && provider
                .options()
                .openrouter_provider
                .as_ref()
                .is_none_or(|rule| self.routing.as_ref() == Some(rule))
    }

    pub(crate) fn capture(
        provider: &Provider,
        settings: &ProfileSettings,
        at_ms: i64,
        turn: usize,
        usage: Usage,
        body: Option<Value>,
    ) -> Option<Self> {
        let tier = provider.cache_marks()?;
        if usage.cache_read == 0 && usage.cache_write == 0 {
            return None;
        }
        let config = provider.config();
        let replay = body
            .filter(|body| {
                settings
                    .prompt_cache_prices
                    .iter()
                    .any(|r| r.allow_keep_alive && r.matches(config))
                    && !config.api_key.is_empty()
                    && provider.options().provider_group.is_none()
                    && body.get("thinking").is_none_or(Value::is_null)
                    && body.get("reasoning").is_none_or(Value::is_null)
                    && body.get("reasoning_effort").is_none_or(Value::is_null)
            })
            .and_then(|body| {
                let mut bounded = Limit(Vec::new());
                serde_json::to_writer(&mut bounded, &body).ok()?;
                Some(bounded.0)
            });
        Some(Self {
            identity: provider.route_identity(),
            routing: provider.options().openrouter_provider.clone(),
            redact: settings.redact_secrets,
            tier,
            at_ms,
            turn,
            usage,
            replay,
        })
    }

    fn estimate(
        &self,
        plugin: Option<super::OptimizationPlugin>,
        now: i64,
        rates: Option<&Rates>,
    ) -> Value {
        let elapsed = now.saturating_sub(self.at_ms);
        let ttl = self.tier.lifetime_ms();
        let remaining = ttl.saturating_sub(elapsed).clamp(0, ttl);
        let mut result = json!({"tier":self.tier,"last_response_ms":self.at_ms,"remaining_ms":remaining,
            "expires_at_ms":self.at_ms.saturating_add(ttl),"eligible":false});
        let decision = if elapsed < 0 || remaining == 0 {
            "expired"
        } else if let Some(rate) = rates
            && let Some(write) = rate.write(self.tier)
        {
            if !rate.allow_keep_alive {
                "disabled"
            } else if let Some(plugin) = plugin {
                if self.replay.is_none() {
                    "unavailable"
                } else {
                    let prefix = self.usage.cache_read.saturating_add(self.usage.cache_write);
                    let (cost, savings, state) = (plugin.refresh)(
                        [prefix, self.usage.input],
                        [rate.input, rate.output, rate.cache_read, write],
                        remaining,
                        ttl,
                    );
                    result["estimated_keep_alive_usd"] = json!(cost);
                    result["estimated_savings_usd"] = json!(savings);
                    result["eligible"] = json!(state == "eligible");
                    state
                }
            } else {
                "disabled"
            }
        } else {
            "unpriced"
        };
        result["state"] = json!(decision);
        result
    }
}

impl Session {
    /// Installing or removing the policy never rearms an existing prompt.
    pub fn set_optimization_plugin(&mut self, plugin: Option<super::OptimizationPlugin>) {
        self.optimization_plugin = plugin;
        self.summary_plan = None;
        if let Some(clock) = &mut self.cache_clock {
            clock.replay = None;
        }
    }

    pub(crate) fn configure_cache_tier(
        &self,
        provider: &mut Provider,
        route: &crate::inference::ModelIdentity,
    ) {
        // Only an adaptive personal chat needs a ledger read.
        let setting = self.settings.prompt_cache_ttl.as_str();
        let machine_paced = self.scheduled || self.child;
        let timing = match (setting, machine_paced) {
            ("auto", false) => usage::summary(&self.directory)
                .unwrap_or_default()
                .timing_for(&route.model, &route.provider),
            _ => usage::Summary::default(),
        };
        let tier = Tier::from_summary(
            setting,
            machine_paced,
            &timing,
            chrono::Utc::now().timestamp_millis(),
        );
        provider
            .set_cache_tier(tier.supported(provider.config(), &self.settings.prompt_cache_prices));
    }

    pub(crate) fn can_retain_prompt(
        &self,
        controls: &crate::TurnControls,
        final_reply: bool,
    ) -> bool {
        self.input == crate::SessionInput::Native
            && !self.child
            && !self.scheduled
            && !controls.defer_history()
            && final_reply
    }

    fn cache_provider(&self, config: Config, mut options: GenerationOptions) -> Result<Provider> {
        ensure!(
            config.kind == ProviderKind::Auto && options.provider_group.is_none(),
            "This route does not support native cache maintenance"
        );
        if let Some(clock) = &self.cache_clock {
            options.cache_tier = clock.tier;
        }
        Provider::new_with_options(config, options)
    }

    /// Read-only. A cache mark is never proof that the provider accepted a write.
    pub fn prompt_cache_status(
        &self,
        config: Config,
        options: GenerationOptions,
        now_ms: i64,
    ) -> Value {
        let Ok(provider) = self.cache_provider(config, options) else {
            return json!({"state":"unsupported","eligible":false});
        };
        if provider.cache_marks().is_none() {
            return json!({"state":"unsupported","eligible":false});
        }
        self.cache_status_from_profile(&provider, now_ms)
    }

    fn cache_status_from_profile(&self, provider: &Provider, now_ms: i64) -> Value {
        let Ok(settings) = ProfileSettings::load(&self.profile_root) else {
            return json!({"state":"unavailable","eligible":false});
        };
        let rate = settings
            .prompt_cache_prices
            .iter()
            .find(|r| r.matches(provider.config()));
        let mut status = match &self.cache_clock {
            Some(clock) if clock.matches(provider, &settings) => {
                clock.estimate(self.optimization_plugin, now_ms, rate)
            }
            _ => json!({"state":"cold","eligible":false}),
        };
        status["model"] = json!(provider.config().model);
        status["priced"] = json!(rate.is_some());
        if let Some(rate) = rate {
            status["prices_per_million_usd"] = json!({"input":rate.input,"output":rate.output,
                "cache_read":rate.cache_read,"write_5m":rate.write_5m,"write_1h":rate.write_1h});
        }
        status
    }

    /// One explicit private-owner request. Never infer a warm prefix from
    /// an earlier session, from a different account or from an estimate.
    pub async fn keep_prompt_cache_alive(
        &mut self,
        config: Config,
        options: GenerationOptions,
    ) -> Result<Value> {
        self.keep_alive_at(config, options, || chrono::Utc::now().timestamp_millis())
            .await
    }

    async fn keep_alive_at(
        &mut self,
        config: Config,
        options: GenerationOptions,
        now: impl Fn() -> i64,
    ) -> Result<Value> {
        let mut decision = self.prompt_cache_status(config.clone(), options.clone(), now());
        decision["sent"] = json!(false);
        if decision["eligible"] != true {
            return Ok(decision);
        }
        let provider = self.cache_provider(config.clone(), options.clone())?;
        // Recheck consent, price, expiry and routing together before consuming the replay.
        let mut current = self.cache_status_from_profile(&provider, now());
        if current["eligible"] != true {
            current["sent"] = json!(false);
            return Ok(current);
        }
        let mut clock = self.cache_clock.take().context("No warm cache")?;
        let payload = clock.replay.take().context("No replayable prompt")?;
        let mut body: Value = serde_json::from_slice(&payload)?;
        body["max_tokens"] = json!(1);
        // A failed or cancelled request disarms the replay. In particular,
        // losing a response must not bill for an automatic second attempt.
        let output = provider.refresh_cache(&mut body).await?;
        let usage = output
            .usage
            .context("The cache refresh did not return metered usage")?;
        let at_ms = now();
        let route = crate::inference::effective_identity(&provider);
        let record = usage::Record {
            at_ms,
            turn: clock.turn,
            model: route.model,
            route: route.provider,
            cache_ttl: Some(clock.tier),
            keep_alive: true,
            prepared_summary_micros: None,
            usage,
        };
        usage::append(&self.directory, &record)?;
        if let Some(error) = output.maintenance_error {
            return Err(error);
        }
        if usage.cache_read > 0 && usage.cache_write == 0 {
            // A single user turn buys at most one refresh. A later real
            // response can arm a new one.
            clock.usage = usage;
            clock.at_ms = at_ms;
            self.cache_clock = Some(clock);
        }
        Ok(
            json!({"sent":true,"usage":record,"cache":self.prompt_cache_status(config,options,at_ms)}),
        )
    }
}

#[cfg(test)]
mod tests;
