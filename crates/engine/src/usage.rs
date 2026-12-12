//! Token usage each provider request reported, kept per conversation in `usage.jsonl` so that
//! earlier requests stay attributed to the model and route that served them.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const LEDGER: &str = "usage.jsonl";

/// Tokens in one request. `input` counts only the prompt tokens read at full price.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

fn count(value: &Value, pointer: &str) -> Option<u64> {
    value.pointer(pointer).and_then(Value::as_u64)
}

impl Usage {
    /// Every prompt token: uncached, read from the cache, and written to it.
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// The share of the prompt read from the cache. None when nothing was read, as Hermes omits
    /// the figure rather than showing an alarming 0%.
    pub fn cache_hit_percent(&self) -> Option<u64> {
        (self.cache_read > 0).then(|| {
            let read = u128::from(self.cache_read);
            let prompt = u128::from(self.input) + read + u128::from(self.cache_write);
            (read * 100 / prompt) as u64
        })
    }

    pub fn add(&mut self, other: &Usage) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }

    /// Chat Completions: `prompt_tokens` includes the cached tokens.
    pub(crate) fn chat(usage: &Value) -> Option<Self> {
        let prompt = count(usage, "/prompt_tokens")?;
        let cache_read = count(usage, "/prompt_tokens_details/cached_tokens").unwrap_or(0);
        let cache_write = count(usage, "/prompt_tokens_details/cache_write_tokens").unwrap_or(0);
        Some(Self {
            input: prompt
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            output: count(usage, "/completion_tokens").unwrap_or(0),
            cache_read,
            cache_write,
        })
    }

    /// Responses: `input_tokens` includes the cached tokens.
    pub(crate) fn responses(usage: &Value) -> Option<Self> {
        let input = count(usage, "/input_tokens")?;
        let cache_read = count(usage, "/input_tokens_details/cached_tokens").unwrap_or(0);
        Some(Self {
            input: input.saturating_sub(cache_read),
            output: count(usage, "/output_tokens").unwrap_or(0),
            cache_read,
            cache_write: 0,
        })
    }

    /// Anthropic reports uncached, cache-read and cache-write tokens apart. A later event's
    /// counts are running totals, so each one present replaces the earlier figure.
    pub(crate) fn update_anthropic(&mut self, usage: &Value) {
        let fields: [(&str, &mut u64); 4] = [
            ("/input_tokens", &mut self.input),
            ("/output_tokens", &mut self.output),
            ("/cache_read_input_tokens", &mut self.cache_read),
            ("/cache_creation_input_tokens", &mut self.cache_write),
        ];
        for (pointer, field) in fields {
            if let Some(value) = count(usage, pointer) {
                *field = value;
            }
        }
    }
}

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
        usage,
    };
    if append(directory, &record).is_err() {
        let _ = events.try_send(crate::Event::Warning(
            "Could not record token usage for this request.".into(),
        ));
    }
    let _ = events.try_send(crate::Event::Usage(record));
    Ok(())
}

pub(crate) fn append(directory: &Path, record: &Record) -> Result<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(directory.join(LEDGER))?;
    fs2::FileExt::lock_exclusive(&file)?;
    // Normal appends inspect just the final byte. Repair a torn write before adding
    // a new line, or the new record would become part of the damaged one.
    if file.metadata()?.len() != 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0];
        file.read_exact(&mut last)?;
        if last != [b'\n'] {
            file.rewind()?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            file.set_len(complete_lines(&bytes).len() as u64)?;
            file.seek(SeekFrom::End(0))?;
        }
    }
    file.write_all(&line)?;
    Ok(())
}

fn complete_lines(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(&[], |end| &bytes[..=end])
}

/// Read only complete records. A crash may split even a UTF-8 character on the last line.
pub fn read(directory: &Path) -> Result<Vec<Record>> {
    let mut file = match fs::File::open(directory.join(LEDGER)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        file => file.context("Could not read token usage")?,
    };
    fs2::FileExt::lock_shared(&file).context("Could not read token usage")?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .context("Could not read token usage")?;
    complete_lines(&bytes)
        .split_inclusive(|b| *b == b'\n')
        .map(|line| serde_json::from_slice(line).context("Token usage record is damaged"))
        .collect()
}

pub fn total(records: &[Record]) -> Usage {
    records.iter().fold(Usage::default(), |mut total, record| {
        total.add(&record.usage);
        total
    })
}

#[cfg(test)]
mod tests;
