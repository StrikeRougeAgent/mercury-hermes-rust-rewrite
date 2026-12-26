//! Token usage each provider request reported, kept per conversation in `usage.jsonl` so that
//! earlier requests stay attributed to the model and route that served them.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

mod ledger;
pub(crate) mod tokens;
pub(crate) use ledger::append;
pub use ledger::{Summary, read, summary};
pub use tokens::{Meter, Usage};

const LEDGER: &str = "usage.jsonl";

/// One provider request in a conversation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Unix milliseconds when the reply finished.
    pub at_ms: i64,
    /// Index of the turn in the conversation history.
    pub turn: usize,
    pub model: String,
    pub route: String,
    /// The lifetime the request's cache marks asked for. None when it carried no marks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<crate::prompt_cache::Tier>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub keep_alive: bool,
    /// Cost computed from metered tokens and this route's configured prices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared_summary_micros: Option<u64>,
    #[serde(flatten)]
    pub usage: Usage,
}

/// Keep what one request spent with the model and route that served it, and tell the client.
pub(crate) fn record(
    directory: &Path,
    identity: Option<&crate::inference::ModelIdentity>,
    turn: usize,
    (usage, cache_ttl): (Usage, Option<crate::prompt_cache::Tier>),
    events: &async_channel::Sender<crate::Event>,
) -> Result<()> {
    let identity = identity.context("A reply arrived before its route was chosen")?;
    let route = match &identity.group {
        Some(group) => format!("{}/{group}", identity.provider),
        None => identity.provider.clone(),
    };
    let record = Record {
        at_ms: chrono::Utc::now().timestamp_millis(),
        turn,
        model: identity.model.clone(),
        route,
        cache_ttl,
        keep_alive: false,
        prepared_summary_micros: None,
        usage,
    };
    if let Err(error) = append(directory, &record) {
        let _ = events.try_send(crate::Event::Warning(crate::storage_cause::refused(
            "Could not record token usage for this request",
            &error,
        )));
    }
    let _ = events.try_send(crate::Event::Usage(record));
    Ok(())
}

pub fn total(records: &[Record]) -> Usage {
    records.iter().fold(Usage::default(), |mut total, record| {
        total.add(&record.usage);
        total
    })
}

#[cfg(test)]
mod tests;
