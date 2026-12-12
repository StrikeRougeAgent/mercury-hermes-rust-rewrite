//! Which lifetime prompt cache marks ask for, following Hermes `prompt_caching.cache_ttl`.
//!
//! A one-hour entry costs twice the input price to write, against 1.25 times for five minutes,
//! so `auto` keeps machine-paced work (routines, delegated agents) on five minutes. A person's
//! chat starts on five minutes too and moves to one hour from the turn that ends its first pause
//! longer than five minutes. By then the five-minute entry has expired, so the marks never change
//! on a warm prefix, and the move is kept for the rest of the chat.
use crate::usage::Record;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The pause after which a chat counts as paced by a person.
const UPGRADE_AFTER_MS: i64 = 5 * 60 * 1000;

/// The settings `prompt_cache_ttl` accepts.
pub const SETTINGS: [&str; 3] = ["auto", "5m", "1h"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    #[default]
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl Tier {
    /// The `cache_control` value Anthropic reads, on its own API or through OpenRouter.
    pub(crate) fn mark(self) -> Value {
        match self {
            Self::FiveMinutes => json!({"type":"ephemeral"}),
            Self::OneHour => json!({"type":"ephemeral","ttl":"1h"}),
        }
    }

    /// The tier for the next request of a chat whose earlier requests are `earlier`.
    pub fn choose(setting: &str, machine_paced: bool, earlier: &[Record], now_ms: i64) -> Self {
        match setting {
            "5m" => Self::FiveMinutes,
            "1h" => Self::OneHour,
            _ if machine_paced => Self::FiveMinutes,
            _ => {
                let upgraded = earlier
                    .iter()
                    .any(|record| record.cache_ttl == Some(Self::OneHour));
                let paused = earlier
                    .last()
                    .is_some_and(|record| now_ms.saturating_sub(record.at_ms) > UPGRADE_AFTER_MS);
                if upgraded || paused {
                    Self::OneHour
                } else {
                    Self::FiveMinutes
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
