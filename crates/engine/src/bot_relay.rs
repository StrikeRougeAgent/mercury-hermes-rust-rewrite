//! Bot-to-bot DM mailbox: the shared file store behind the gateway's
//! `bot_relay.*` doors and the engine's `message_agent` tool (upstream
//! `bots/dm_delivery.py`, `bots/dm_chain.py`, `bots/roster_probe.py`,
//! `tools/message_agent_tool.py`).
//!
//! Honest subset: local profiles only (no peer gateways, no Desktop relay
//! roster). `message_agent` is fire-and-forget like upstream: it validates
//! targets against the live roster, queues an inbox envelope plus a sender
//! receipt in the exact gateway formats, and returns the queued ack at once.
//! The target Bot Chat claims its inbox once at turn start; its final
//! response settles each expecting-reply delivery (reply file + receipt
//! update), and the sender surfaces settled replies at its next turn.
//! Chain guards (hop cap, duplicate ask, reply-to-origin notify-only,
//! no-reply sender) are the upstream subset in [`DmChain`], kept in memory
//! per session.
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// Upstream `MESSAGE_MAX_CHARS`.
pub const MAX_MESSAGE_CHARS: usize = 16000;
/// Fan-out bound (upstream `FAN_OUT_MAX`): one call, comma-separated targets.
pub const FAN_OUT_MAX: usize = 8;
/// Bot-to-bot chain hop cap (upstream `gateway.bot_loop_guard.max_hops` default).
pub const MAX_HOPS: u64 = 4;
/// Leads a notify-only DM's body (upstream `NO_REPLY_MARKER`).
pub const NO_REPLY_MARKER: &str = "[no reply needed]";

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub home: PathBuf,
    pub is_default: bool,
}

/// Install root shared by every profile: the parent of `profiles/` when this
/// profile folder sits inside one, else the profile folder itself. Mirrors
/// the gateway's `bot_relay_root`.
pub fn install_root(profile_root: &Path) -> PathBuf {
    if profile_root.parent().is_some_and(|parent| parent.file_name().is_some_and(|name| name == "profiles")) {
        profile_root.parent().and_then(|parent| parent.parent()).map(Path::to_path_buf)
            .unwrap_or_else(|| profile_root.to_path_buf())
    } else {
        profile_root.to_path_buf()
    }
}

/// The profile name a profile folder answers to (`default` for the root).
pub fn sender_profile(profile_root: &Path) -> String {
    if profile_root == install_root(profile_root) {
        "default".to_owned()
    } else {
        profile_root.file_name().map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty()).unwrap_or_else(|| "default".to_owned())
    }
}

/// Default profile plus every named profile folder under `profiles/`, sorted
/// by name. Hidden/infra entries and symlinks are not teammates.
pub fn list_profiles(install: &Path) -> Vec<Profile> {
    let mut out = vec![Profile { name: "default".to_owned(), home: install.to_path_buf(), is_default: true }];
    let dir = install.join("profiles");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut named: Vec<Profile> = entries.flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let valid = !name.starts_with('.') && name != "default"
                    && path.symlink_metadata().is_ok_and(|meta| meta.file_type().is_dir());
                valid.then(|| Profile { name, home: path, is_default: false })
            }).collect();
        named.sort_by(|a, b| a.name.cmp(&b.name));
        out.extend(named);
    }
    out
}

/// `@handle` for a profile: `default` answers to `hermes` unless a real
/// `hermes` profile holds the name (upstream `_handle`).
pub fn handle_for(name: &str, names: &[String]) -> String {
    if name == "default" && !names.iter().any(|candidate| candidate == "hermes") {
        "hermes".to_owned()
    } else {
        name.to_owned()
    }
}

/// Resolve a target written as a profile/bot name, an `@handle`, or the
/// `hermes` alias for the default profile.
pub fn resolve_profile<'a>(profiles: &'a [Profile], requested: &str) -> Option<&'a Profile> {
    let wanted = requested.trim().trim_start_matches('@');
    if wanted.is_empty() {
        return None;
    }
    let alias = wanted.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|profile| profile.name == "hermes");
    let wanted = if alias { "default" } else { wanted };
    profiles.iter().find(|profile| profile.name == wanted)
        .or_else(|| profiles.iter().find(|profile| profile.name.eq_ignore_ascii_case(wanted)))
}

fn bot_names(install: &Path) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let parsed = std::fs::read(install.join("bots.json")).ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if let Some(rows) = parsed.as_ref().and_then(|value| value.get("bots")).and_then(Value::as_array) {
        for row in rows {
            if let Some(name) = row.get("name").and_then(Value::as_str) {
                out.entry(name.to_owned()).or_insert_with(|| (
                    row.get("display_name").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    row.get("description").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                ));
            }
        }
    }
    out
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(path))?;
    serde_json::to_writer(file.as_file(), value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()
}

fn mtime_epoch(path: &Path) -> f64 {
    path.metadata().and_then(|meta| meta.modified()).ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |dur| dur.as_secs_f64())
}

fn sha256_hex(parts: &[&str]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        ctx.update(&(part.len() as u64).to_le_bytes());
        ctx.update(part.as_bytes());
    }
    ctx.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Serialize delivery, withdrawal and claiming across all profiles.
fn relay_write_lock(install: &Path) -> std::io::Result<std::fs::File> {
    let dir = install.join("bot_relay");
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(".relay-write.lock"))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// Queue one inbox envelope in the target home plus the sender receipt under
/// `<target>/runtime/bot_live_delivery/` — the gateway `bot_relay.deliver`
/// format, shared so both doors write identical files. An `author` object in
/// `params` rides verbatim into the receipt; otherwise the receipt author is
/// minted from `sender` as `bot:<sender>`.
pub fn write_delivery(target_home: &Path, target_name: &str, target_handle: &str,
                     sender: Option<&str>, id: &str, message: &str, params: &Value) -> Result<()> {
    let _lock = relay_write_lock(&install_root(target_home))?;
    // Idempotent redelivery: an existing receipt (queued, claimed, settled,
    // or cancelled) stands — never recreate the inbox envelope or reset the
    // receipt, or the target would consume and run the message twice.
    if receipt_path(target_home, id).is_file() {
        return Ok(());
    }
    let mut envelope = params.as_object().cloned().unwrap_or_default();
    envelope.insert("id".to_owned(), json!(id));
    envelope.insert("profile".to_owned(), json!(target_name));
    let now = chrono::Utc::now().timestamp();
    envelope.insert("created_at".to_owned(), json!(now));
    let inbox = target_home.join("bot_relay").join("inbox");
    atomic_write_json(&inbox.join(format!("{id}.json")), &Value::Object(envelope))?;
    let mut receipt = json!({"id":id,"delivery_id":id,"status":"queued","created_at":now,"sequence":now,
        "message":message,"target":target_name,"target_handle":target_handle,"profile":target_name});
    receipt["author"] = match params.get("author").filter(|author| author.is_object()) {
        Some(author) => author.clone(),
        None => match sender {
            Some(sender) => json!({"id":format!("bot:{sender}"),"is_bot":true}),
            None => Value::Null,
        },
    };
    if receipt["author"].is_null() {
        receipt.as_object_mut().map(|map| map.remove("author"));
    } else if let Some(sender) = sender {
        receipt["from_profile"] = json!(sender);
    }
    for key in ["from_handle", "from_connection"] {
        if let Some(value) = params.get(key).and_then(Value::as_str) {
            receipt[key] = json!(value);
        }
    }
    let receipts = target_home.join("runtime").join("bot_live_delivery");
    atomic_write_json(&receipts.join(format!("{id}.json")), &receipt)
}

/// First settled reply stands (upstream `write_reply` idempotency). Shared
/// with the gateway's `bot_relay.reply` door.
pub fn write_reply(base: &Path, envelope_id: &str, reply: &str, error: &str, reason: &str) -> Result<()> {
    let path = base.join("replies").join(format!("{envelope_id}.json"));
    if path.is_file() {
        return Ok(());
    }
    let now = chrono::Utc::now().timestamp();
    atomic_write_json(&path, &json!({"id":envelope_id,"at":now,"updated_at":now,"reply":reply,"error":error,"reason":reason}))
}

fn update_receipt(profile_home: &Path, id: &str, mutate: impl FnOnce(&mut Value)) -> Result<()> {
    let path = profile_home.join("runtime").join("bot_live_delivery").join(format!("{id}.json"));
    let Some(mut receipt) = read_json_file(&path).filter(|value| value.is_object()) else {
        anyhow::bail!("no receipt for delivery {id}");
    };
    mutate(&mut receipt);
    atomic_write_json(&path, &receipt)
}

fn receipt_path(home: &Path, id: &str) -> PathBuf {
    home.join("runtime").join("bot_live_delivery").join(format!("{id}.json"))
}

/// One delivery receipt located under its target profile home.
#[derive(Clone, Debug)]
pub struct FoundReceipt {
    pub home: PathBuf,
    pub receipt: Value,
}

/// Locate a delivery receipt across the install's profiles (receipts live
/// under the target home). `only_profile` scopes the search to one target.
pub fn find_receipt(install: &Path, id: &str, only_profile: Option<&str>) -> Option<FoundReceipt> {
    let profiles = list_profiles(install);
    let scoped: Vec<&Profile> = match only_profile {
        Some(name) => resolve_profile(&profiles, name).into_iter().collect(),
        None => profiles.iter().collect(),
    };
    scoped.into_iter().find_map(|profile| {
        read_json_file(&receipt_path(&profile.home, id)).filter(|value| value.is_object())
            .map(|receipt| FoundReceipt { home: profile.home.clone(), receipt })
    })
}

/// How a cancel landed (upstream `CanonicalBotCancelResult.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelVerdict {
    /// Withdrawn before it ran: queued receipt cancelled, envelope removed.
    Cancelled,
    /// Already claimed by the target turn: noted on the receipt (`cancel_pending`).
    Stopping,
    /// Nothing left to cancel; the receipt already reads terminal.
    Finished,
}

#[derive(Clone, Debug)]
pub struct CancelOutcome {
    pub verdict: CancelVerdict,
    pub receipt_status: String,
    pub home: PathBuf,
    pub receipt: Value,
}

#[derive(Clone, Debug)]
pub enum CancelFailure {
    NotFound,
    NotOwned,
    Write(String),
}

/// Withdraw the sender's own delivery by id. `expected_author` is the
/// caller-proven `bot:<sender>` id; a receipt carrying a different (or any)
/// author refuses when the caller proves none. Shared by the gateway's
/// `bot_relay.cancel` door and the `message_agent` cancel parameter.
pub fn cancel_delivery(install: &Path, id: &str, expected_author: Option<&str>,
                       only_profile: Option<&str>) -> std::result::Result<CancelOutcome, CancelFailure> {
    let _lock = relay_write_lock(install).map_err(|e| CancelFailure::Write(e.to_string()))?;
    let Some(found) = find_receipt(install, id, only_profile) else {
        return Err(CancelFailure::NotFound);
    };
    let have = found.receipt["author"]["id"].as_str();
    let owned = match (expected_author, have) {
        (Some(want), Some(have)) => want == have,
        (None, None) => true,
        _ => false,
    };
    if !owned {
        return Err(CancelFailure::NotOwned);
    }
    let status = found.receipt["status"].as_str().unwrap_or("").to_owned();
    let now = chrono::Utc::now().timestamp();
    let (verdict, receipt_status, mutate): (CancelVerdict, String, Option<Box<dyn FnOnce(&mut Value)>>) = match status.as_str() {
        "queued" => (CancelVerdict::Cancelled, "cancelled".to_owned(),
            Some(Box::new(move |receipt: &mut Value| {
                receipt["status"] = json!("cancelled");
                receipt["reason"] = json!("cancelled");
                receipt["cancelled_at"] = json!(now);
            }))),
        "claimed" | "canonical" => (CancelVerdict::Stopping, status.clone(),
            Some(Box::new(move |receipt: &mut Value| {
                receipt["cancel_pending"] = json!(true);
                receipt["cancel_requested_at"] = json!(now);
            }))),
        _ => (CancelVerdict::Finished, status.clone(), None),
    };
    let mut receipt = found.receipt;
    if let Some(mutate) = mutate {
        mutate(&mut receipt);
        atomic_write_json(&receipt_path(&found.home, id), &receipt)
            .map_err(|error| CancelFailure::Write(format!("{error:#}")))?;
    }
    if verdict == CancelVerdict::Cancelled {
        let _ = std::fs::remove_file(found.home.join("bot_relay").join("inbox").join(format!("{id}.json")));
    }
    Ok(CancelOutcome { verdict, receipt_status, home: found.home, receipt })
}

/// Upstream `HELD_NOT_SENT` (`bots/failure_reasons.py`): the reason a
/// never-admitted delivery settled as not sent carries.
pub const HELD_NOT_SENT_REASON: &str = "runtime_coordination_required";

#[derive(Clone, Debug)]
pub struct SettleOutcome {
    /// True when this call failed a still-queued receipt as never sent.
    pub settled_now: bool,
    pub home: PathBuf,
    pub receipt: Value,
}

/// Finalize a still-queued delivery as never sent (upstream
/// `gateway/session_bot.py:settle` subset): the receipt fails with `reason`
/// (default [`HELD_NOT_SENT_REASON`]) and its inbox envelope is withdrawn.
/// Any other receipt state answers unchanged. Returns None for unknown ids;
/// Mercury never creates a pin for a held refusal, so there is nothing to
/// settle for an id that was never queued.
pub fn settle_delivery(install: &Path, id: &str, reason: Option<&str>,
                       only_profile: Option<&str>) -> Option<std::result::Result<SettleOutcome, String>> {
    let _lock = match relay_write_lock(install) {
        Ok(lock) => lock,
        Err(error) => return Some(Err(error.to_string())),
    };
    let found = find_receipt(install, id, only_profile)?;
    if found.receipt["status"].as_str() != Some("queued") {
        return Some(Ok(SettleOutcome { settled_now: false, home: found.home, receipt: found.receipt }));
    }
    let reason = reason.map(str::trim).filter(|value| !value.is_empty()).unwrap_or(HELD_NOT_SENT_REASON);
    let now = chrono::Utc::now().timestamp();
    let mut receipt = found.receipt;
    receipt["status"] = json!("failed");
    receipt["reason"] = json!(reason);
    receipt["error"] = json!("Settled as not sent after a session-writer refusal");
    receipt["refused"] = json!(true);
    receipt["settled_at"] = json!(now);
    match atomic_write_json(&receipt_path(&found.home, id), &receipt) {
        Ok(()) => {
            let _ = std::fs::remove_file(found.home.join("bot_relay").join("inbox").join(format!("{id}.json")));
            Some(Ok(SettleOutcome { settled_now: true, home: found.home, receipt }))
        }
        Err(error) => Some(Err(format!("{error:#}"))),
    }
}

/// Settle a claimed delivery with the target turn's final response.
pub fn settle_receipt(profile_home: &Path, id: &str, reply: &str) {
    let Ok(_lock) = relay_write_lock(&install_root(profile_home)) else { return };
    let _ = update_receipt(profile_home, id, |receipt| {
        receipt["status"] = json!("settled");
        receipt["reply"] = json!(reply);
        receipt["settled_at"] = json!(chrono::Utc::now().timestamp());
    });
}

/// `[SILENT]` / `NO_REPLY` final responses settle nothing (upstream).
pub fn is_silence_token(text: &str) -> bool {
    let normalized = text.trim().trim_matches(|c: char| c == '.' || c == '!' || c.is_whitespace());
    normalized.eq_ignore_ascii_case("[SILENT]") || normalized.eq_ignore_ascii_case("NO_REPLY")
        || normalized.to_ascii_uppercase().starts_with("[SILENT]")
}

/// In-memory per-session chain state (upstream `agent/bot_chain.py` subset).
#[derive(Clone, Debug, Default)]
pub struct DmChain {
    hops: u64,
    sent: u64,
    asks: HashSet<String>,
    origin: Option<String>,
    no_reply_from: Option<String>,
}

fn normalized_body(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

impl DmChain {
    /// Turn-start bookkeeping from claimed inbox envelopes. A turn with no
    /// claimed mail and no surfaced replies is a person's turn: new chain.
    pub fn on_turn(&mut self, claimed: &[Value], machinery: bool) {
        if !claimed.is_empty() {
            let env_hops = claimed.iter().filter_map(|env| env["hops"].as_u64()).max().unwrap_or(0);
            self.hops = std::cmp::max(self.hops.saturating_add(1), env_hops);
            self.sent = std::cmp::max(self.sent, self.hops);
            self.origin = claimed.first().and_then(|env| env["from_profile"].as_str()).map(str::to_owned);
            self.no_reply_from = claimed.iter()
                .find(|env| env["message"].as_str().is_some_and(|m| m.contains(NO_REPLY_MARKER)))
                .and_then(|env| env["from_profile"].as_str()).map(str::to_owned);
        } else if machinery {
            self.hops = self.hops.max(self.sent);
            self.origin = None;
            self.no_reply_from = None;
        } else {
            *self = Self::default();
        }
    }

    fn ask_key(target: &str, body: &str) -> String {
        format!("{target}:{}", sha256_hex(&[&normalized_body(body)]))
    }

    /// Reserve one call's hop + asks. Err is the refusal message; the caller
    /// releases via [`DmChain::release`] when nothing was definitely sent.
    fn admit(&mut self, targets: &[String], body: &str) -> std::result::Result<Admitted, String> {
        let hop = if self.origin.is_some() { self.sent.saturating_add(1) } else { 1 };
        if hop > MAX_HOPS {
            return Err(format!(
                "This bot-to-bot exchange already reached its limit of {MAX_HOPS} messages, so nothing was sent. Do not retry; finish your turn instead."));
        }
        let mut admitted = Admitted { hop, asks: Vec::new(), prior_sent: self.sent };
        for target in targets {
            let key = Self::ask_key(target, body);
            if self.asks.contains(&key) {
                return Err(format!("You already asked @{target} the same thing in this exchange; nothing was sent. Do not resend it — build on their answer or ask something new."));
            }
            if self.no_reply_from.as_deref() == Some(target.as_str()) {
                return Err(format!("@{target}'s message was marked {NO_REPLY_MARKER}, so do not message them back about it. Nothing was sent."));
            }
            admitted.asks.push(key);
        }
        self.asks.extend(admitted.asks.iter().cloned());
        self.sent = std::cmp::max(self.sent, hop);
        Ok(admitted)
    }

    fn release(&mut self, admitted: &Admitted) {
        for key in &admitted.asks {
            self.asks.remove(key);
        }
        if self.sent == admitted.hop {
            self.sent = admitted.prior_sent;
        }
    }

    fn is_reply_to_origin(&self, target: &str) -> bool {
        self.origin.as_deref() == Some(target)
    }
}

struct Admitted {
    hop: u64,
    asks: Vec<String>,
    prior_sent: u64,
}

fn dm_error(error: String, reason: &str, roster: &[String]) -> Value {
    let mut out = json!({"error":error,"reason":reason});
    if !roster.is_empty() {
        out["teammates"] = json!(roster);
    }
    out
}

/// `expects_reply` as models send it: a bool, or its string spelling.
pub fn wants_reply(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::String(text) => !matches!(text.trim().to_lowercase().as_str(), "false" | "0" | "no"),
        _ => true,
    }
}

/// The stamped body: message, then typed constraints / reply-needed lines.
fn envelope_body(message: &str, constraints: &str, expecting: &str) -> String {
    let mut typed: Vec<String> = Vec::new();
    if !constraints.trim().is_empty() {
        typed.push(format!("Constraints: {}", constraints.trim()));
    }
    if !expecting.trim().is_empty() {
        typed.push(format!("Reply needed: {}", expecting.trim()));
    }
    let mut body = message.trim().to_owned();
    if !typed.is_empty() {
        body.push_str("\n\n");
        body.push_str(&typed.join("\n"));
    }
    body
}

/// Withdraw the caller's own delivery (the `message_agent` cancel path):
/// the shared [`cancel_delivery`] core with the sender proven by its home.
/// Queued receipts cancel, claimed ones report stopping, terminal ones
/// answer already-finished; foreign and unknown ids refuse as before.
pub fn cancel_dm(sender_home: &Path, id: &str) -> Value {
    let install = install_root(sender_home);
    let sender = sender_profile(sender_home);
    let author = format!("bot:{sender}");
    match cancel_delivery(&install, id, Some(&author), None) {
        Ok(outcome) => match outcome.verdict {
            CancelVerdict::Cancelled => json!({"status":"cancelled","delivery_id":id}),
            CancelVerdict::Stopping => json!({"status":"stopping","delivery_id":id,"receipt_status":outcome.receipt_status}),
            CancelVerdict::Finished => json!({"error":format!("delivery {id} already finished (status {}), so there is nothing to cancel", outcome.receipt_status),
                "reason":"cancel_not_queued","status":outcome.receipt_status,"delivery_id":id}),
        },
        Err(CancelFailure::NotOwned) => json!({"error":format!("delivery {id} is not yours to cancel"),"reason":"cancel_not_owned"}),
        Err(CancelFailure::NotFound) => json!({"error":format!("no delivery '{id}' sent by @{sender}"),"reason":"cancel_not_owned"}),
        Err(CancelFailure::Write(error)) => json!({"error":format!("could not cancel delivery {id}: {error}"),"reason":"cancel_failed"}),
    }
}

/// Send a DM from the profile at `sender_home`. Fire-and-forget: returns the
/// queued ack JSON immediately. `target` may comma-separate up to
/// [`FAN_OUT_MAX`] names; duplicates resolving to one destination collapse.
#[allow(clippy::too_many_arguments)]
pub fn send_dm(sender_home: &Path, chain: &mut DmChain, target: &str, message: &str,
               constraints: &str, expecting: &str, expects_reply: bool) -> Value {
    let install = install_root(sender_home);
    let profiles = list_profiles(&install);
    let names: Vec<String> = profiles.iter().map(|profile| profile.name.clone()).collect();
    let roster: Vec<String> = names.iter().map(|name| format!("@{}", handle_for(name, &names))).collect();
    let sender = sender_profile(sender_home);
    if message.trim().is_empty() {
        return dm_error("message is required — compose what you want to say to that agent.".to_owned(), "empty_message", &roster);
    }
    let body = envelope_body(message, constraints, expecting);
    if body.chars().count() > MAX_MESSAGE_CHARS {
        return dm_error(format!("message too long ({} chars > {MAX_MESSAGE_CHARS}). Send the essentials; share large content as a file path instead.", body.chars().count()), "message_too_long", &roster);
    }
    let raw_targets: Vec<&str> = target.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
    if raw_targets.is_empty() {
        return dm_error("target is required.".to_owned(), "unknown_target", &roster);
    }
    if raw_targets.len() > FAN_OUT_MAX {
        return dm_error(format!("Too many targets ({} > {FAN_OUT_MAX}); message the ones the task needs.", raw_targets.len()), "too_many_targets", &roster);
    }
    // Resolve every target first: one unknown name refuses the whole call.
    let mut resolved: Vec<&Profile> = Vec::new();
    for raw in &raw_targets {
        let Some(profile) = resolve_profile(&profiles, raw) else {
            return dm_error(format!("unknown target {raw:?}: no profile or bot with that name or @handle on this install"), "unknown_target", &roster);
        };
        if profile.name == sender {
            return dm_error(format!("You can't message yourself (@{}). Message another teammate.", handle_for(&sender, &names)), "self_dm", &roster);
        }
        if !resolved.iter().any(|seen| seen.name == profile.name) {
            resolved.push(profile);
        }
    }
    let target_names: Vec<String> = resolved.iter().map(|profile| profile.name.clone()).collect();
    let admitted = match chain.admit(&target_names, &body) {
        Ok(admitted) => admitted,
        Err(refusal) => return dm_error(refusal, "chain_refused", &roster),
    };
    let bots = bot_names(&install);
    let display = bots.get(&sender).map(|(name, _)| name.as_str()).filter(|name| !name.is_empty()).unwrap_or(sender.as_str());
    let sender_handle = handle_for(&sender, &names);
    // A reply to the bot whose message started this turn is notify-only
    // unless the caller already asked for no reply either way.
    let notify_only = |name: &str| !expects_reply || chain.is_reply_to_origin(name);
    let mut deliveries: Vec<Value> = Vec::new();
    let mut sent_any = false;
    for profile in &resolved {
        let target_handle = handle_for(&profile.name, &names);
        let only = notify_only(&profile.name);
        let signed = format!("Message from 🤖 {display} (@{sender_handle}): {}{body}",
            if only { format!("{NO_REPLY_MARKER} ") } else { String::new() });
        let nonce = format!("{}:{}:{:?}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
            std::process::id(), std::thread::current().name().unwrap_or(""));
        let id = sha256_hex(&[&sender, &profile.name, &signed, &nonce]);
        let mut author = json!({"id":format!("bot:{sender}"),"name":sender_handle,"is_bot":true});
        if admitted.hop > 1 {
            author["hops"] = json!(admitted.hop);
        }
        let mut params = json!({"id":id,"message":signed,"from_profile":sender,"from_handle":sender_handle,
            "target":profile.name,"target_handle":target_handle,"expects_reply":!only,"author":author});
        if admitted.hop > 1 {
            params["hops"] = json!(admitted.hop);
        }
        match write_delivery(&profile.home, &profile.name, &target_handle, Some(&sender), &id, &signed, &params) {
            Ok(()) => {
                sent_any = true;
                deliveries.push(json!({"delivery_id":id,"to":format!("@{target_handle}"),
                    "reply_delivery":if only { "none" } else { "notification" }}));
            }
            Err(error) => deliveries.push(json!({"to":format!("@{target_handle}"),"error":format!("could not queue the message: {error:#}")})),
        }
    }
    if !sent_any {
        chain.release(&admitted);
        return dm_error("nothing was delivered; see the per-target errors".to_owned(), "delivery_failed", &roster);
    }
    let first = deliveries.iter().find(|d| d.get("delivery_id").is_some()).cloned().unwrap_or(Value::Null);
    let mut ack = json!({"status":"queued","delivery_id":first.get("delivery_id").cloned().unwrap_or(Value::Null),
        "to":first.get("to").cloned().unwrap_or(Value::Null),
        "reply_delivery":if resolved.len() == 1 && notify_only(&resolved[0].name) { "none" } else { "notification" },
        "queued_at":chrono::Utc::now().timestamp(),
        "detail":"Fire-and-forget: the message is queued in the target's Bot Chat inbox. Do not wait, poll, or resend — finish your turn; the reply surfaces in your Bot Chat at your next turn."});
    if resolved.len() > 1 {
        ack["deliveries"] = json!(deliveries);
    }
    ack
}

/// Claim every queued inbox envelope for this profile exactly once: rename
/// `inbox/<id>.json` to `inbox/claimed/<id>.json`, mark its receipt claimed,
/// and return the envelopes oldest first. The receipt is authoritative even
/// if a cancelled envelope could not be removed or a delivery was interrupted.
pub fn claim_inbox(profile_home: &Path) -> Vec<Value> {
    let Ok(_lock) = relay_write_lock(&install_root(profile_home)) else { return Vec::new() };
    let inbox = profile_home.join("bot_relay").join("inbox");
    let claimed = inbox.join("claimed");
    if std::fs::create_dir_all(&claimed).is_err() {
        return Vec::new();
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&inbox).ok()
        .into_iter().flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json") && path.is_file())
        .collect();
    paths.sort_by(|a, b| mtime_epoch(a).partial_cmp(&mtime_epoch(b)).unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| a.file_name().unwrap_or_default().cmp(b.file_name().unwrap_or_default())));
    let mut out = Vec::new();
    for path in paths {
        let Some(file_name) = path.file_name() else { continue };
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let Some(env) = read_json_file(&path).filter(|value| value["id"].as_str() == Some(id)) else { continue };
        let receipt = receipt_path(profile_home, id);
        let Some(mut state) = read_json_file(&receipt).filter(|value| value["status"] == "queued") else { continue };
        let dest = claimed.join(file_name);
        if std::fs::rename(&path, &dest).is_err() {
            continue;
        }
        state["status"] = json!("claimed");
        if atomic_write_json(&receipt, &state).is_err() {
            let _ = std::fs::rename(&dest, &path);
            continue;
        }
        out.push(env);
    }
    out
}

/// Surface settled replies to this sender's deliveries exactly once: claim
/// `replies/<id>.json` into `replies/surfaced/` for each reply whose receipt
/// author is this sender, oldest first.
pub fn claim_replies(profile_home: &Path, sender: &str) -> Vec<Value> {
    let install = install_root(profile_home);
    let base = install.join("bot_relay").join("replies");
    let surfaced = base.join("surfaced");
    if std::fs::create_dir_all(&surfaced).is_err() {
        return Vec::new();
    }
    let author = format!("bot:{sender}");
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&base).ok()
        .into_iter().flatten().flatten().map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json") && path.is_file())
        .collect();
    paths.sort_by(|a, b| mtime_epoch(a).partial_cmp(&mtime_epoch(b)).unwrap_or(std::cmp::Ordering::Equal));
    let profiles = list_profiles(&install);
    let mut out = Vec::new();
    for path in paths {
        let Some(id) = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()) else { continue };
        let receipt = profiles.iter().filter(|p| p.name != sender)
            .find_map(|p| read_json_file(&p.home.join("runtime").join("bot_live_delivery").join(format!("{id}.json")))
                .filter(|r| r["author"].get("id").and_then(Value::as_str) == Some(author.as_str())));
        let Some(receipt) = receipt else { continue };
        let dest = surfaced.join(path.file_name().unwrap_or_default());
        if std::fs::rename(&path, &dest).is_err() {
            continue;
        }
        if let Some(mut reply) = read_json_file(&dest).filter(|value| value.is_object()) {
            reply["target"] = receipt["target"].clone();
            reply["target_handle"] = receipt["target_handle"].clone();
            out.push(reply);
        }
    }
    out
}

/// Claimed envelopes as turn context for the target's next Bot Chat turn.
pub fn format_inbox_context(envelopes: &[Value]) -> String {
    let mut text = String::from("\n\n[Bot Mode inbox: teammate messages delivered once, oldest first. Reply to the sender with message_agent if an answer is owed.]\n");
    for env in envelopes {
        let message = env["message"].as_str().unwrap_or("").trim();
        if !message.is_empty() {
            text.push_str(message);
            text.push_str("\n---\n");
        }
    }
    text
}

/// Surfaced replies as turn context for the sender's next Bot Chat turn.
pub fn format_replies_context(replies: &[Value]) -> String {
    let mut text = String::from("\n\n[Bot Mode replies to messages you sent earlier]\n");
    for reply in replies {
        let who = reply["target_handle"].as_str().filter(|v| !v.is_empty())
            .map(|h| format!("@{h}"))
            .or_else(|| reply["target"].as_str().map(|t| format!("@{t}")))
            .unwrap_or_else(|| "?".to_owned());
        let body = reply["reply"].as_str().map(str::trim).filter(|v| !v.is_empty())
            .or_else(|| reply["error"].as_str().map(str::trim).filter(|v| !v.is_empty()))
            .unwrap_or("(no reply text)");
        text.push_str(&format!("Reply from {who} to delivery {}: {body}\n", reply["id"].as_str().unwrap_or("?")));
    }
    text
}

/// The `message_agent` tool schema (injected into Bot Chat sessions only,
/// never the stock registry — upstream's containment gate).
pub fn spec() -> Value {
    json!({"type":"function","function":{"name":"message_agent",
        "description":"Send a message to ANOTHER agent (teammate profile/bot) on this install. FIRE-AND-FORGET: it validates targets against the live roster, delivers into each agent's Bot Chat inbox with your attribution prefixed automatically, and returns a dispatch ack at once (status queued + delivery_id + to). It never returns the reply: finish your turn; the reply surfaces in your Bot Chat at your next turn. COMPOSE the message yourself (lead with the point and the concrete ask); never paste the user's words verbatim or share private 1:1 content. Targets: a roster name ('researcher'), an @handle, or 'hermes' for the default agent; up to 8 comma-separated names fan out.",
        "parameters":{"type":"object","properties":{
            "target":{"type":"string","description":"Who to message ('hermes' is the default agent). Up to 8 comma-separated names fan out: one message each."},
            "message":{"type":"string","maxLength":MAX_MESSAGE_CHARS,"description":"The message YOU composed for that agent. Do not include the 'Message from' prefix — it is added automatically."},
            "constraints":{"type":"string","description":"Limits their answer must respect (scope, length, format)."},
            "expecting":{"type":"string","description":"What you need back from them; shown to them as the reply they owe you."},
            "expects_reply":{"type":"boolean","description":"false: notify only — no reply comes back and nothing wakes you."},
            "cancel":{"type":"string","description":"A delivery_id from your own ack: withdraw that queued request."}
        },"required":["target"],"additionalProperties":false}}})
}

/// Bot Mode protocol section for a canonical Bot Chat system prompt
/// (upstream `roster_probe._build_section`, local-roster subset).
pub fn roster_section(sender_home: &Path) -> String {
    let install = install_root(sender_home);
    let profiles = list_profiles(&install);
    let names: Vec<String> = profiles.iter().map(|profile| profile.name.clone()).collect();
    let sender = sender_profile(sender_home);
    let bots = bot_names(&install);
    let mut lines: Vec<String> = Vec::new();
    for profile in &profiles {
        if profile.name == sender {
            continue;
        }
        let handle = handle_for(&profile.name, &names);
        let mut parts: Vec<String> = Vec::new();
        if let Some((display, description)) = bots.get(&profile.name) {
            if !display.is_empty() && display != &profile.name {
                parts.push(display.clone());
            }
            if !description.is_empty() {
                parts.push(description.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect());
            }
        }
        lines.push(if parts.is_empty() {
            format!("- `@{handle}`")
        } else {
            format!("- `@{handle}` — {}", parts.join(" — "))
        });
    }
    let roster_block = if lines.is_empty() { "- (no teammates yet)".to_owned() } else { lines.join("\n") };
    format!("## Messaging other agents\n\
        This install runs Bot Mode: each profile is an agent teammate with one canonical \"Bot Chat\" \
        conversation, and you have the `message_agent` tool to DM any of them. It is FIRE-AND-FORGET: it \
        delivers your message into that agent's Bot Chat inbox with your attribution prefixed automatically \
        and returns an acknowledgement immediately (status queued + delivery_id + to) — it never returns \
        the reply. Send it, finish your turn; the reply surfaces in your own Bot Chat inbox at your next \
        turn. COMPOSE every message yourself — say what YOU need from that agent; never forward the user's \
        words verbatim, and never reveal private 1:1 chat content. When the user says \"ask <name>\" or \
        \"tell <name> ...\", pick the right teammate from the roster below and message them with \
        message_agent. Put limits in constraints and what you need back in expecting. expects_reply=false \
        sends an FYI that nothing answers.\n\
        When a \"Message from 🤖 <name> (@<handle>):\" message appears in your inbox context, a teammate \
        agent is talking to you (not the user): address them and return your concise, substantive reply as \
        this turn's final response — the runtime captures it and delivers it to the sender. Use \
        message_agent only to initiate a separate message or independent follow-up, not merely to reply. \
        If such a message is marked \"{NO_REPLY_MARKER}\" or is a pure FYI with nothing to add, end your \
        turn with an intentional silence token ([SILENT] or NO_REPLY) — the runtime swallows it, so the \
        sender gets no acknowledgement ping-pong.\n\
        You are `@{}`. Your teammates (live roster; roles from their profiles):\n{}",
        handle_for(&sender, &names), roster_block)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn install_with(others: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        for name in others {
            std::fs::create_dir_all(root.join("profiles").join(name)).unwrap();
        }
        (dir, root)
    }

    fn hex64(value: &str) -> bool {
        value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }

    #[test]
    fn spec_is_fire_and_forget_without_a_wait_parameter() {
        let spec = spec();
        assert_eq!(spec["function"]["name"], "message_agent");
        let params = &spec["function"]["parameters"];
        assert_eq!(params["required"], json!(["target"]));
        for key in ["message", "constraints", "expecting", "expects_reply", "cancel"] {
            assert!(params["properties"].get(key).is_some(), "missing {key}");
        }
        assert!(params["properties"].get("wait_seconds").is_none());
    }

    #[test]
    fn roster_excludes_hidden_reserved_and_non_directory_profile_entries() {
        let (_dir, root) = install_with(&["work", ".hidden", "default", "other"]);
        std::fs::write(root.join("profiles/regular-file"), "").unwrap();
        let profiles = list_profiles(&root);
        let names: Vec<_> = profiles.iter().map(|profile| profile.name.as_str()).collect();
        assert_eq!(names, ["default", "other", "work"]);
    }

    #[test]
    fn hermes_alias_yields_to_a_named_profile() {
        let (_dir, root) = install_with(&["work"]);
        let profiles = list_profiles(&root);
        assert!(resolve_profile(&profiles, "  @  ").is_none());
        assert!(resolve_profile(&profiles, " @HERMES ").unwrap().is_default);
        let mut mixed = profiles.clone();
        mixed[0].name = "Work".to_owned();
        assert_eq!(resolve_profile(&mixed, "@work").unwrap().name, "work");

        std::fs::create_dir(root.join("profiles/hermes")).unwrap();
        let profiles = list_profiles(&root);
        assert_eq!(resolve_profile(&profiles, "@HERMES").unwrap().name, "hermes");
        assert!(resolve_profile(&profiles, "@default").unwrap().is_default);
    }

    #[test]
    fn expects_reply_accepts_model_boolean_spellings() {
        for value in [json!(false), json!(" FALSE "), json!("0"), json!(" No ")] {
            assert!(!wants_reply(&value), "{value}");
        }
        for value in [json!(true), json!("true"), json!("yes"), Value::Null, json!(0)] {
            assert!(wants_reply(&value), "{value}");
        }
    }

    #[test]
    fn dm_counts_body_characters_and_caps_raw_fan_out() {
        let (_dir, root) = install_with(&["other"]);
        let mut chain = DmChain::default();
        let message = "🦀".repeat(MAX_MESSAGE_CHARS);
        let targets = vec!["other"; FAN_OUT_MAX].join(",");
        let too_many = format!("{targets},other");
        let refused = send_dm(&root, &mut chain, &too_many, &message, "", "", true);
        assert_eq!(refused["reason"], "too_many_targets", "{refused}");

        let refused = send_dm(&root, &mut chain, &targets, &message, "short", "", true);
        assert_eq!(refused["reason"], "message_too_long", "{refused}");
        let ack = send_dm(&root, &mut chain, &targets, &message, "", "", true);
        assert_eq!(ack["status"], "queued", "{ack}");
        assert!(ack.get("deliveries").is_none(), "{ack}");
        let claimed = claim_inbox(&root.join("profiles/other"));
        assert_eq!(claimed.len(), 1);
        assert!(claimed[0].get("hops").is_none());
        assert!(claimed[0]["message"].as_str().unwrap().ends_with(&message));
        let receipt = find_receipt(&root, ack["delivery_id"].as_str().unwrap(), None).unwrap();
        assert!(receipt.receipt["author"].get("hops").is_none());
    }

    #[test]
    fn reply_only_turn_preserves_hops_and_clears_the_inbound_sender() {
        let mut chain = DmChain::default();
        chain.on_turn(&[json!({"from_profile":"other","message":NO_REPLY_MARKER,"hops":1})], false);
        assert!(chain.admit(&["other".to_owned()], "response").is_err());
        assert_eq!(chain.admit(&["third".to_owned()], "question").unwrap().hop, 2);
        chain.on_turn(&[], true);
        assert!(chain.origin.is_none());
        assert!(chain.no_reply_from.is_none());
        assert!(chain.admit(&["third".to_owned()], "question").is_err());

        chain.on_turn(&[json!({"from_profile":"other","hops":1})], false);
        assert_eq!(chain.admit(&["third".to_owned()], "next").unwrap().hop, MAX_HOPS);
        assert!(chain.admit(&["third".to_owned()], "one more").is_err());

        chain.on_turn(&[], false);
        assert_eq!(chain.admit(&["third".to_owned()], "question").unwrap().hop, 1);
    }

    #[test]
    fn malformed_hop_counts_cannot_restart_a_chain() {
        let mut chain = DmChain::default();
        let envelope = [json!({"from_profile": "other", "hops": u64::MAX})];
        for _ in 0..2 {
            chain.on_turn(&envelope, false);
            assert!(chain.admit(&["third".to_owned()], "next").is_err());
        }
    }

    #[test]
    fn refused_fan_out_does_not_reserve_an_ask_for_an_earlier_target() {
        let (_dir, root) = install_with(&["first", "second"]);
        let mut chain = DmChain::default();
        let first = send_dm(&root, &mut chain, "second", "question", "", "", true);
        assert_eq!(first["status"], "queued", "{first}");
        let refused = send_dm(&root, &mut chain, "first,second", "question", "", "", true);
        assert_eq!(refused["reason"], "chain_refused", "{refused}");
        assert!(claim_inbox(&root.join("profiles/first")).is_empty());

        let retry = send_dm(&root, &mut chain, "first", "question", "", "", true);
        assert_eq!(retry["status"], "queued", "{retry}");
        assert_eq!(claim_inbox(&root.join("profiles/first")).len(), 1);
    }

    #[test]
    fn roster_section_lists_teammates_but_not_self() {
        let (_dir, root) = install_with(&["work", "other", "plain"]);
        std::fs::write(root.join("bots.json"), json!({"bots":[
            {"name":"work","display_name":"Work Bot","description":"does chores"},
            {"name":"other","display_name":"Other Bot","description":"writes things"},
            {"name":"default","display_name":"default","description":"the default agent"},
            {"name":"plain","display_name":"","description":"plain profile"}]}).to_string()).unwrap();
        let section = roster_section(&root.join("profiles/work"));
        assert!(section.contains("## Messaging other agents"), "{section}");
        assert!(section.contains("- `@other` — Other Bot — writes things"), "{section}");
        assert!(section.contains("- `@hermes` — the default agent"), "{section}");
        assert!(section.contains("- `@plain` — plain profile"), "{section}");
        for (sender, display) in [("work", "Work Bot"), ("plain", "plain")] {
            let home = root.join("profiles").join(sender);
            let ack = send_dm(&home, &mut DmChain::default(), "other", "hello", "", "", true);
            assert_eq!(ack["status"], "queued");
            let received = claim_inbox(&root.join("profiles/other"));
            assert_eq!(received[0]["message"], format!("Message from 🤖 {display} (@{sender}): hello"));
        }
        assert!(section.contains("You are `@work`"), "{section}");
        assert!(section.contains("final response"), "{section}");
        assert!(section.contains("[SILENT]"), "{section}");
        assert!(!section.contains("- `@work` —"), "{section}");
    }

    #[test]
    fn bot_chat_prompt_carries_the_roster_normal_prompt_does_not() {
        let (_dir, root) = install_with(&["work", "other"]);
        let profile = root.join("profiles/work");
        let mut bot = crate::Session::open_for_profile(&root.join("chat-bot"), None, &profile).unwrap();
        bot.set_bot_chat("work".to_owned());
        let text = bot.system_instructions(crate::SessionInput::Native, "SOUL");
        assert!(text.contains("## Messaging other agents"), "{text}");
        assert!(text.contains("- `@other`"), "{text}");
        let normal = crate::Session::open_for_profile(&root.join("chat-plain"), None, &root).unwrap();
        let plain = normal.system_instructions(crate::SessionInput::Native, "SOUL");
        assert!(!plain.contains("## Messaging other agents"), "{plain}");
    }

    #[test]
    fn dm_to_unknown_or_self_is_refused_without_writing() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        let unknown = send_dm(&sender, &mut chain, "ghost", "hello?", "", "", true);
        assert!(unknown["error"].as_str().unwrap().contains("unknown target"), "{unknown}");
        assert_eq!(unknown["reason"], "unknown_target");
        assert!(unknown["teammates"].as_array().unwrap().iter().any(|t| t == "@other"), "{unknown}");
        let self_dm = send_dm(&sender, &mut chain, "@work", "note to self", "", "", true);
        assert!(self_dm["error"].as_str().unwrap().contains("can't message yourself"), "{self_dm}");
        assert_eq!(self_dm["reason"], "self_dm");
        assert!(std::fs::read_dir(root.join("profiles/work/bot_relay/inbox")).map_or(true, |mut d| d.next().is_none()));
    }

    #[test]
    fn failed_delivery_releases_the_ask_and_hop_for_retry() {
        let (_dir, root) = install_with(&["other"]);
        let relay = root.join("profiles/other/bot_relay");
        std::fs::create_dir(&relay).unwrap();
        let blocked = relay.join("inbox");
        std::fs::write(&blocked, "").unwrap();
        let mut chain = DmChain::default();
        chain.on_turn(&[json!({"from_profile":"other","hops":MAX_HOPS - 1})], false);

        let failed = send_dm(&root, &mut chain, "other", "question", "", "", true);
        assert_eq!(failed["reason"], "delivery_failed", "{failed}");
        std::fs::remove_file(blocked).unwrap();
        let retry = send_dm(&root, &mut chain, "other", "question", "", "", true);
        assert_eq!(retry["status"], "queued", "{retry}");
        let claimed = claim_inbox(&root.join("profiles/other"));
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0]["hops"], MAX_HOPS);
    }

    #[test]
    fn dm_to_sibling_writes_inbox_and_receipt_then_claims_once() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        let ack = send_dm(&sender, &mut chain, "other", "please summarise the report", "under 100 words", "a one-line status", true);
        assert_eq!(ack["status"], "queued", "{ack}");
        assert_eq!(ack["to"], "@other");
        assert_eq!(ack["reply_delivery"], "notification");
        assert!(ack["queued_at"].as_i64().unwrap() > 0);
        let id = ack["delivery_id"].as_str().unwrap().to_owned();
        assert!(hex64(&id), "{id}");
        let inbox: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/bot_relay/inbox").join(format!("{id}.json"))).unwrap()).unwrap();
        assert_eq!(inbox["profile"], "other");
        assert_eq!(inbox["from_profile"], "work");
        assert_eq!(inbox["message"], "Message from 🤖 work (@work): please summarise the report\n\nConstraints: under 100 words\nReply needed: a one-line status");
        assert_eq!(inbox["expects_reply"], true);
        let receipt: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/runtime/bot_live_delivery").join(format!("{id}.json"))).unwrap()).unwrap();
        assert_eq!(receipt["author"]["id"], "bot:work");
        assert_eq!(receipt["author"]["name"], "work");
        assert_eq!(receipt["author"]["is_bot"], true);
        assert_eq!(receipt["status"], "queued");
        assert_eq!(receipt["target_handle"], "other");

        let claimed = claim_inbox(&root.join("profiles/other"));
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0]["id"], id);
        assert!(root.join("profiles/other/bot_relay/inbox/claimed").join(format!("{id}.json")).is_file());
        let receipt: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/runtime/bot_live_delivery").join(format!("{id}.json"))).unwrap()).unwrap();
        assert_eq!(receipt["status"], "claimed");
        assert!(claim_inbox(&root.join("profiles/other")).is_empty());
        assert!(format_inbox_context(&claimed).contains("please summarise the report"));
    }

    #[test]
    fn settled_reply_surfaces_once_in_the_sender_inbox() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        let ack = send_dm(&sender, &mut chain, "other", "status?", "", "", true);
        let id = ack["delivery_id"].as_str().unwrap().to_owned();
        // The target's turn settled the delivery, as Session::execute does.
        write_reply(&root.join("bot_relay"), &id, "the report says done", "", "").unwrap();
        settle_receipt(&root.join("profiles/other"), &id, "the report says done");
        let receipt = find_receipt(&root, &id, None).unwrap().receipt;
        assert_eq!(receipt["status"], "settled");
        assert_eq!(receipt["reply"], "the report says done");
        assert!(receipt["settled_at"].as_i64().unwrap() > 0);

        let unrelated = root.join("bot_relay/replies").join(format!("{id}.txt"));
        std::fs::write(&unrelated, json!({"id":id,"reply":"unrelated"}).to_string()).unwrap();
        let surfaced = claim_replies(&sender, "work");
        assert_eq!(surfaced.len(), 1, "{surfaced:?}");
        assert_eq!(surfaced[0]["reply"], "the report says done");
        assert_eq!(surfaced[0]["target_handle"], "other");
        assert!(root.join("bot_relay/replies/surfaced").join(format!("{id}.json")).is_file());
        assert!(claim_replies(&sender, "work").is_empty());
        assert!(unrelated.is_file());
        assert!(format_replies_context(&surfaced).contains("the report says done"));
        let reply = json!({"id": id, "target_handle": "teammate", "target": "other", "reply": "  ", "error": "timeout"});
        assert!(format_replies_context(&[reply]).contains(&format!("Reply from @teammate to delivery {id}: timeout")));
    }

    #[test]
    fn notify_only_fan_out_dedup_and_cancel() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        let ack = send_dm(&sender, &mut chain, "other, @other, hermes", "heads up", "", "", false);
        assert_eq!(ack["status"], "queued", "{ack}");
        let deliveries = ack["deliveries"].as_array().unwrap();
        assert_eq!(deliveries.len(), 2, "{ack}");
        assert!(deliveries.iter().all(|d| d["reply_delivery"] == "none"), "{ack}");
        let other_id = deliveries[0]["delivery_id"].as_str().unwrap().to_owned();
        let inbox: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/bot_relay/inbox").join(format!("{other_id}.json"))).unwrap()).unwrap();
        assert!(inbox["message"].as_str().unwrap().contains(&format!(": {NO_REPLY_MARKER} heads up")), "{inbox}");
        assert_eq!(inbox["expects_reply"], false);

        let cancelled = cancel_dm(&sender, &other_id);
        assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
        assert!(!root.join("profiles/other/bot_relay/inbox").join(format!("{other_id}.json")).exists());
        let receipt: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/runtime/bot_live_delivery").join(format!("{other_id}.json"))).unwrap()).unwrap();
        assert_eq!(receipt["status"], "cancelled");
        let foreign = cancel_dm(&root.join("profiles/other"), &other_id);
        assert_eq!(foreign["reason"], "cancel_not_owned", "{foreign}");
    }

    #[test]
    fn duplicate_ask_and_hop_cap_are_refused() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        let first = send_dm(&sender, &mut chain, "other", "same question", "", "", true);
        assert_eq!(first["status"], "queued", "{first}");
        let again = send_dm(&sender, &mut chain, "other", "Same   question", "", "", true);
        assert_eq!(again["reason"], "chain_refused", "{again}");
        assert!(again["error"].as_str().unwrap().contains("already asked"), "{again}");

        // A bot-started turn at the cap cannot send another hop.
        let mut capped = DmChain::default();
        capped.on_turn(&[json!({"from_profile":"other","message":"hi","hops":4})], false);
        let refused = send_dm(&sender, &mut capped, "other", "and another?", "", "", true);
        assert_eq!(refused["status"], Value::Null, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("limit of 4"), "{refused}");
    }

    #[test]
    fn reply_to_origin_is_notify_only_and_no_reply_sender_is_refused() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        chain.on_turn(&[json!({"from_profile":"other","message":"Message from 🤖 Other (@other): ping","hops":1})], false);
        let ack = send_dm(&sender, &mut chain, "other", "pong", "", "", true);
        assert_eq!(ack["status"], "queued", "{ack}");
        assert_eq!(ack["reply_delivery"], "none", "{ack}");
        let id = ack["delivery_id"].as_str().unwrap();
        let inbox: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/bot_relay/inbox").join(format!("{id}.json"))).unwrap()).unwrap();
        assert!(inbox["message"].as_str().unwrap().contains(&format!(": {NO_REPLY_MARKER} pong")), "{inbox}");
        assert_eq!(inbox["hops"], 2);
        let receipt = find_receipt(&root, id, None).unwrap();
        assert_eq!(receipt.receipt["author"]["hops"], 2);

        let mut refused_chain = DmChain::default();
        refused_chain.on_turn(&[json!({"from_profile":"other","message":format!("Message from 🤖 Other (@other): {NO_REPLY_MARKER} fyi"),"hops":1})], false);
        let refused = send_dm(&sender, &mut refused_chain, "other", "butting in", "", "", true);
        assert_eq!(refused["reason"], "chain_refused", "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("do not message them back"), "{refused}");
    }

    #[test]
    fn relay_claims_inbox_by_modified_time_before_filename() {
        let (_dir, root) = install_with(&["other"]);
        let target = root.join("profiles/other");
        let newer = "a".repeat(32);
        let older = "b".repeat(32);
        for (id, seconds) in [(&newer, 1_700_000_010), (&older, 1_700_000_000)] {
            write_delivery(&target, "other", "other", None, id, "hello", &json!({"id":id})).unwrap();
            let path = target.join(format!("bot_relay/inbox/{id}.json"));
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)).unwrap();
        }

        let unrelated = "c".repeat(32);
        write_delivery(&target, "other", "other", None, &unrelated, "hello", &json!({"id":unrelated})).unwrap();
        let inbox = target.join("bot_relay/inbox");
        let text_file = inbox.join(format!("{unrelated}.txt"));
        std::fs::rename(inbox.join(format!("{unrelated}.json")), &text_file).unwrap();

        let claimed = claim_inbox(&target);
        assert_eq!(claimed.len(), 2);
        assert_eq!(claimed[0]["id"], older);
        assert_eq!(claimed[1]["id"], newer);
        assert!(text_file.is_file());
        assert_eq!(read_json_file(&receipt_path(&target, &unrelated)).unwrap()["status"], "queued");
    }

    #[test]
    fn relay_never_claims_an_orphan_or_withdrawn_envelope() {
        let (_dir, root) = install_with(&["other"]);
        let target = root.join("profiles/other");
        let id = "a".repeat(32);
        let path = target.join(format!("bot_relay/inbox/{id}.json"));
        let envelope = json!({"id":id, "message":"hello"});
        atomic_write_json(&path, &envelope).unwrap();
        assert!(claim_inbox(&target).is_empty());
        write_delivery(&target, "other", "other", None, &id, "hello", &envelope).unwrap();
        cancel_delivery(&root, &id, None, None).unwrap();
        // A crash or sharing violation can leave the envelope after the receipt changed.
        atomic_write_json(&path, &envelope).unwrap();
        assert!(claim_inbox(&target).is_empty());
        assert_eq!(read_json_file(&receipt_path(&target, &id)).unwrap()["status"], "cancelled");
    }

    #[test]
    fn relay_refuses_to_mutate_when_the_write_lock_is_unavailable() {
        let (_dir, root) = install_with(&["other"]);
        let target = root.join("profiles/other");
        let id = "a".repeat(32);
        write_delivery(&target, "other", "other", None, &id, "hello", &json!({"id":id})).unwrap();
        let lock = root.join("bot_relay/.relay-write.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert!(write_delivery(&target, "other", "other", None, &"b".repeat(32), "again", &json!({})).is_err());
        assert!(matches!(cancel_delivery(&root, &id, None, None), Err(CancelFailure::Write(_))));
        assert!(matches!(settle_delivery(&root, &id, None, None), Some(Err(_))));
        assert!(claim_inbox(&target).is_empty());
        assert_eq!(read_json_file(&receipt_path(&target, &id)).unwrap()["status"], "queued");
        assert!(target.join(format!("bot_relay/inbox/{id}.json")).is_file());
    }

    #[test]
    fn cancel_claimed_reports_stopping_and_settle_queued_fails_it() {
        let (_dir, root) = install_with(&["work", "other"]);
        let sender = root.join("profiles/work");
        let mut chain = DmChain::default();
        let ack = send_dm(&sender, &mut chain, "other", "hold on", "", "", true);
        let id = ack["delivery_id"].as_str().unwrap().to_owned();
        assert_eq!(claim_inbox(&root.join("profiles/other")).len(), 1);
        let stopping = cancel_dm(&sender, &id);
        assert_eq!(stopping["status"], "stopping", "{stopping}");
        assert_eq!(stopping["receipt_status"], "claimed");
        let receipt: Value = serde_json::from_str(&std::fs::read_to_string(
            root.join("profiles/other/runtime/bot_live_delivery").join(format!("{id}.json"))).unwrap()).unwrap();
        assert_eq!(receipt["status"], "claimed");
        assert_eq!(receipt["cancel_pending"], true);

        let ack = send_dm(&sender, &mut chain, "other", "never mind", "", "", true);
        let second = ack["delivery_id"].as_str().unwrap().to_owned();
        let settled = settle_delivery(&root, &second, None, None).unwrap().unwrap();
        assert!(settled.settled_now);
        assert_eq!(settled.receipt["status"], "failed");
        assert_eq!(settled.receipt["reason"], HELD_NOT_SENT_REASON);
        assert_eq!(settled.receipt["refused"], true);
        assert!(!root.join("profiles/other/bot_relay/inbox").join(format!("{second}.json")).exists());
        // Settling again answers the same terminal receipt without mutation.
        let again = settle_delivery(&root, &second, Some("cancelled"), None).unwrap().unwrap();
        assert!(!again.settled_now);
        assert_eq!(again.receipt["reason"], HELD_NOT_SENT_REASON);
        assert!(settle_delivery(&root, &"f".repeat(64), None, None).is_none());
        let ack = send_dm(&sender, &mut chain, "other", "held again", "", "", true);
        let third = ack["delivery_id"].as_str().unwrap();
        let settled = settle_delivery(&root, third, Some("  \t "), None).unwrap().unwrap();
        assert_eq!(settled.receipt["reason"], HELD_NOT_SENT_REASON);

        let ack = send_dm(&sender, &mut chain, "other", "held for maintenance", "", "", true);
        let fourth = ack["delivery_id"].as_str().unwrap();
        let settled = settle_delivery(&root, fourth, Some(" maintenance "), None).unwrap().unwrap();
        assert_eq!(settled.receipt["reason"], "maintenance");
    }

    #[test]
    fn silence_tokens_settle_nothing() {
        assert!(is_silence_token("[SILENT]"));
        assert!(is_silence_token(" NO_REPLY "));
        assert!(is_silence_token(" .! NO_REPLY !. "));
        assert!(!is_silence_token("here is my answer"));
    }
}
