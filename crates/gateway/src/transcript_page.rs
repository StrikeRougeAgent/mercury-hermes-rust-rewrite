//! Which rows one page of a stored transcript holds, and the backward cursor stock clients
//! follow to the page before it.
//!
//! Stock Hermes answers a `latest` read with `has_more` and `next_cursor`, and the client sends
//! the cursor back as `before_cursor` to fetch the rows older than the page it already holds.
//! A cursor identifies the oldest returned row by position and a fingerprint of its ID and
//! content. Appends keep that row stable. Replacing it, switching profiles or views, or
//! opening a branch invalidates the cursor.
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The rows a read asked for: `include_compacted` picks the display view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum View {
    Active,
    Display,
}

impl View {
    pub(crate) fn from_include_compacted(include_compacted: bool) -> Self {
        if include_compacted {
            Self::Display
        } else {
            Self::Active
        }
    }
}

/// The transcript a cursor belongs to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scope<'a> {
    pub profile: &'a str,
    pub session: &'a str,
    pub view: View,
}

/// The read a client asked for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request<'a> {
    pub latest: bool,
    pub limit: usize,
    pub offset: usize,
    pub before_cursor: Option<&'a str>,
}

/// The rows `start..end` of the transcript, whether older (`latest`) or newer rows remain, and
/// the cursor for the page before this one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub start: usize,
    pub end: usize,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Cursor {
    v: u8,
    profile: String,
    session: String,
    view: View,
    row: u64,
    message: String,
}

impl Cursor {
    fn at(scope: Scope<'_>, message: &Value) -> Option<Self> {
        // Imported turns have positional IDs that survive a rewrite. Bind the
        // cursor to the payload, excluding mutable turn status and compaction.
        let payload = [
            "message_id",
            "role",
            "content",
            "attachments",
            "tool_calls",
            "tool_call_id",
            "name",
        ]
        .map(|key| &message[key]);
        let fingerprint =
            blake3::hash(&serde_json::to_vec(&payload).expect("a transcript row serializes"));
        Some(Self {
            v: 1,
            profile: scope.profile.to_owned(),
            session: scope.session.to_owned(),
            view: scope.view,
            row: message["row_id"].as_u64()?,
            message: fingerprint.to_hex().to_string(),
        })
    }

    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("a cursor serializes"))
    }

    fn decode(text: &str) -> Option<Self> {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(text).ok()?).ok()
    }
}

/// The page `request` selects from `messages`, the transcript rows in order.
pub(crate) fn window(
    messages: &[Value],
    scope: Scope<'_>,
    request: Request<'_>,
) -> Result<Window, &'static str> {
    let len = messages.len();
    let (start, end) = match request.before_cursor {
        Some(text) => {
            if !request.latest {
                return Err("before_cursor pages backward and needs order=latest");
            }
            if request.offset > 0 {
                return Err("before_cursor is incompatible with offset");
            }
            let end = anchor(messages, scope, text)?;
            (end.saturating_sub(request.limit), end)
        }
        None if request.latest => {
            let end = len.saturating_sub(request.offset);
            (end.saturating_sub(request.limit), end)
        }
        None => {
            let start = request.offset.min(len);
            (start, start.saturating_add(request.limit).min(len))
        }
    };
    let has_more = if request.latest { start > 0 } else { end < len };
    let next_cursor = (request.latest && has_more && start < end)
        .then(|| Cursor::at(scope, &messages[start]))
        .flatten()
        .map(|cursor| cursor.encode());
    Ok(Window {
        start,
        end,
        has_more,
        next_cursor,
    })
}

/// The index of the row a cursor names, which is where the page before it ends.
fn anchor(messages: &[Value], scope: Scope<'_>, text: &str) -> Result<usize, &'static str> {
    let cursor = Cursor::decode(text).filter(|cursor| cursor.v == 1);
    let Some(cursor) = cursor else {
        return Err("before_cursor is not a transcript cursor");
    };
    if cursor.profile != scope.profile || cursor.session != scope.session {
        return Err("before_cursor belongs to a different chat");
    }
    if cursor.view != scope.view {
        return Err("before_cursor was made for a different transcript view");
    }
    // Row IDs stay stable when compacted turns are hidden.
    let index = messages
        .binary_search_by_key(&Some(cursor.row), |row| row["row_id"].as_u64())
        .ok()
        .filter(|&index| Cursor::at(scope, &messages[index]).as_ref() == Some(&cursor));
    index.ok_or("before_cursor no longer matches this transcript")
}

#[cfg(test)]
mod tests;
