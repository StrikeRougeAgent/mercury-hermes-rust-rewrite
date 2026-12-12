//! Saved gateways (connections-registry.tsx): the durable list of machines this
//! profile can open, one Local entry, any number of Remote, Hermes Cloud and SSH
//! entries, and which one new chats use.
//!
//! Version one of `connection.json` kept a single live selection (`mode`, `url`,
//! `ssh`) beside a `saved` array of names. The array had no identity, so a row
//! could only be addressed by position, nothing stopped two rows naming the same
//! gateway, saving a name silently replaced the row that already had it, and
//! removing a row left its sealed session token on disk forever.
//!
//! This registry gives every saved gateway a stable id and a validated, unique
//! label, refuses duplicates by the same keys the Hermes Agent desktop uses (one
//! Local; Remote and Cloud by normalized URL; SSH by `user@host:port`), and keeps
//! the live selection as a projection of the active row. `Config` still carries
//! `mode`/`url`/`ssh`/`tls_ca` because the rest of the app routes from them; the
//! registry is written from the same atomic file, so the two cannot disagree
//! across a crash.
use super::connections::{Mode, Ssh};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// Matches the longest label the gateway rows render without eliding the target.
pub(super) const MAX_LABEL: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Gateway {
    /// Stable identity for actions. Assigned once and never reused, so a row
    /// cannot be retargeted by an insertion elsewhere in the list.
    pub id: String,
    /// The human handle, unique among saved gateways (case-insensitively).
    /// `name` is the version-one spelling and still reads.
    #[serde(alias = "name")]
    pub label: String,
    pub mode: Mode,
    /// Remote and Hermes Cloud gateways.
    pub url: String,
    pub ssh: Ssh,
    #[serde(alias = "tlsCa")]
    pub tls_ca: String,
    /// Unix seconds, for ordering a list the person never reordered.
    pub added: u64,
    /// Unix seconds of the last Use or Connect; `None` if never used.
    pub used: Option<u64>,
}

impl Gateway {
    /// What the row shows under its label.
    pub fn target(&self) -> String {
        match self.mode {
            Mode::Local => "This computer".into(),
            Mode::Cloud if self.url.trim().is_empty() => "Hermes Cloud".into(),
            Mode::Cloud | Mode::Remote => self.url.trim().to_owned(),
            Mode::Ssh => {
                let host = ssh_target(&self.ssh);
                let profile = self.ssh.profile.trim().to_ascii_lowercase();
                if profile.is_empty() { host } else { format!("{host} / {profile}") }
            }
        }
    }
}

/// The stable list of saved gateways and the active row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Registry {
    pub gateways: Vec<Gateway>,
    /// The id of the row new chats use. `Config`'s live selection mirrors it.
    pub active: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs()).unwrap_or(0)
}

/// Duplicate key: at most one Local, Remote and Cloud collide on their URL, and
/// SSH entries collide on `user@host:port` (the default port made explicit, so
/// `box`, `box:22` and `Box` are one machine) and the requested profile.
pub(super) fn key(gateway: &Gateway) -> String {
    match gateway.mode {
        Mode::Local => "local".to_owned(),
        Mode::Remote => format!("url:{}", normalized_url(&gateway.url)),
        Mode::Cloud if gateway.url.trim().is_empty() => format!("cloud:{}", gateway.label.trim().to_lowercase()),
        Mode::Cloud => format!("url:{}", normalized_url(&gateway.url)),
        Mode::Ssh => format!("ssh:{}", gateway.target()),
    }
}

/// Scheme and authority compare case-insensitively; a path does not, because a
/// gateway mounted at `/Mercury` is not the one at `/mercury`. Trailing slashes
/// and surrounding whitespace never distinguish a gateway.
fn normalized_url(url: &str) -> String {
    let url = url.trim();
    match reqwest::Url::parse(url) {
        Ok(parsed) => {
            let mut out = parsed.scheme().to_ascii_lowercase();
            out.push_str("://");
            if let Some(host) = parsed.host_str() { out.push_str(&host.to_ascii_lowercase()); }
            if let Some(port) = parsed.port() { out.push(':'); out.push_str(&port.to_string()); }
            out.push_str(parsed.path().trim_end_matches('/'));
            out
        }
        Err(_) => url.trim_end_matches('/').to_lowercase(),
    }
}

/// The `~/.ssh/config` handle the SSH entry resolves to. The host field accepts a
/// composite (`user@host:port`), so a user or port typed into it is part of the
/// identity even when the separate fields are blank. Only the hostname is case
/// folded: SSH passes a user through unchanged, and `Deploy` is not `deploy`.
fn ssh_target(ssh: &Ssh) -> String {
    let mut host = ssh.host.trim().to_owned();
    let mut user = ssh.user.trim().to_owned();
    if let Some((embedded, rest)) = host.rsplit_once('@') {
        if user.is_empty() { user = embedded.to_owned(); }
        host = rest.to_owned();
    }
    let mut port = ssh.port.trim().to_owned();
    if let Some((rest, embedded)) = host.rsplit_once(':')
        && !embedded.is_empty()
        && embedded.chars().all(|character| character.is_ascii_digit())
    {
        if port.is_empty() { port = embedded.to_owned(); }
        host = rest.to_owned();
    }
    let host = host.to_ascii_lowercase();
    if port.is_empty() { port = "22".to_owned(); }
    if user.is_empty() { format!("{host}:{port}") } else { format!("{user}@{host}:{port}") }
}

fn validate_label(label: &str) -> Result<(), String> {
    let label = label.trim();
    if label.is_empty() { return Err("Name this connection first.".into()); }
    if label.chars().count() > MAX_LABEL { return Err(format!("Names are at most {MAX_LABEL} characters.")); }
    if label.chars().any(char::is_control) { return Err("Names cannot contain control characters.".into()); }
    Ok(())
}

/// Everything a save must pass before it reaches the file, so a broken row never
/// reaches the list: an unreachable URL is refused here rather than failing when
/// the person next selects it.
pub(super) fn validate(gateway: &Gateway) -> Result<(), String> {
    match gateway.mode {
        Mode::Local => {}
        Mode::Remote | Mode::Cloud if gateway.url.trim().is_empty() => {
            if gateway.mode == Mode::Remote { return Err("Enter a remote URL before saving.".into()) }
        }
        Mode::Remote | Mode::Cloud => {
            let url = gateway.url.trim();
            if url.chars().any(char::is_whitespace) { return Err("The remote URL cannot contain spaces.".into()); }
            let parsed = reqwest::Url::parse(url).map_err(|_| "That is not a URL a gateway can be reached at.".to_owned())?;
            if !matches!(parsed.scheme(), "http" | "https") { return Err("Remote gateways use http:// or https://.".into()); }
            if parsed.host_str().is_none_or(str::is_empty) { return Err("The remote URL needs a host.".into()); }
        }
        Mode::Ssh => {
            super::ssh_tunnel::profile_flag(&gateway.ssh.profile)?;
            let target = ssh_target(&gateway.ssh);
            let (rest, port) = target.rsplit_once(':').ok_or("Enter the SSH host first.")?;
            let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
            if host.is_empty() { return Err("Enter the SSH host first.".into()); }
            if host.chars().any(char::is_whitespace) { return Err("The SSH host cannot contain spaces.".into()); }
            let port: u32 = port.parse().map_err(|_| "The SSH port is a number between 1 and 65535.".to_owned())?;
            if port == 0 || port > 65535 { return Err("The SSH port is a number between 1 and 65535.".into()); }
        }
    }
    validate_label(&gateway.label)
}

impl Registry {
    pub fn get(&self, id: &str) -> Option<&Gateway> { self.gateways.iter().find(|gateway| gateway.id == id) }
    pub fn active(&self) -> Option<&Gateway> { self.active.as_deref().and_then(|id| self.get(id)) }
    fn index_of(&self, id: &str) -> Option<usize> { self.gateways.iter().position(|gateway| gateway.id == id) }

    /// The live selection moved to a saved gateway (a tab switch, a removal's
    /// fallback, a restored file): name the row that reaches it. An unsaved
    /// target becomes a row, because every live selection must be visible in the
    /// list it was chosen from.
    pub fn focus(&mut self, mode: Mode, url: &str, ssh: &Ssh, tls_ca: &str) -> Result<Gateway, String> {
        let mut selection = Gateway { mode, url: url.trim().to_owned(), ssh: ssh.clone(), tls_ca: tls_ca.trim().to_owned(), ..Default::default() };
        selection.label = Self::default_label(&selection);
        let selected_key = key(&selection);
        if let Some(active) = self.active() {
            if key(active) == selected_key { return Ok(active.clone()); }
        }
        if let Some(existing) = self.gateways.iter().find(|gateway| key(gateway) == selected_key).cloned() {
            let index = self.index_of(&existing.id).expect("a found gateway has an index");
            self.gateways[index].mode = selection.mode;
            self.gateways[index].url = selection.url;
            self.gateways[index].ssh = selection.ssh;
            self.gateways[index].tls_ca = selection.tls_ca;
            self.gateways[index].used = Some(now());
            self.active = Some(existing.id);
            return Ok(self.gateways[index].clone());
        }
        let id = self.insert(selection).map_err(|(message, _)| message)?;
        self.active = Some(id.clone());
        Ok(self.get(&id).expect("a just-inserted gateway is present").clone())
    }

    fn label_taken(&self, label: &str, except: Option<&str>) -> bool {
        let label = label.trim();
        self.gateways.iter().any(|gateway| Some(gateway.id.as_str()) != except && gateway.label.trim().eq_ignore_ascii_case(label))
    }

    /// `Box`, then `Box (2)`, then `Box (3)`.
    fn unique_label(&self, label: &str) -> String {
        let base = label.trim();
        if !self.label_taken(base, None) { return base.to_owned(); }
        for number in 2..1000 {
            let candidate = format!("{base} ({number})");
            if !self.label_taken(&candidate, None) { return candidate; }
        }
        format!("{base} ({})", now())
    }

    /// A label for a row saved without one: the host (or the URL) it reaches.
    pub fn default_label(gateway: &Gateway) -> String {
        match gateway.mode {
            Mode::Local => "This computer".into(),
            Mode::Ssh => gateway.target(),
            Mode::Cloud if gateway.url.trim().is_empty() => "Hermes Cloud".into(),
            Mode::Remote | Mode::Cloud => reqwest::Url::parse(gateway.url.trim())
                .ok()
                .and_then(|parsed| parsed.host_str().map(|host| match parsed.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host.to_owned(),
                }))
                .unwrap_or_else(|| gateway.url.trim().to_owned()),
        }
    }

    /// A stable id derived from what the row reaches, so two loads of the same
    /// version-one file agree. A row that kept its id through a retarget does not
    /// block a later row for its old target: the suffix makes that id unique.
    fn fresh_id(&self, gateway: &Gateway) -> String {
        let base = key(gateway);
        if self.get(&base).is_none() { return base; }
        (2..).take(self.gateways.len()).map(|number| format!("{base}#{number}")).find(|candidate| self.get(candidate).is_none()).expect("an unused id exists")
    }

    /// Add a row, or refuse it and say which saved row it collides with. The
    /// returned id is what the row is addressed by from then on.
    pub fn add(&mut self, gateway: Gateway) -> Result<String, String> {
        self.insert(gateway).map_err(|(message, _)| message)
    }

    /// The same, but with the row it collided with, so a caller can offer it.
    pub fn insert(&mut self, mut gateway: Gateway) -> Result<String, (String, Option<String>)> {
        if gateway.label.trim().is_empty() { gateway.label = Self::default_label(&gateway); }
        gateway.label = self.unique_label(gateway.label.trim());
        gateway.url = gateway.url.trim().to_owned();
        gateway.tls_ca = gateway.tls_ca.trim().to_owned();
        if let Err(error) = validate(&gateway) { return Err((error, None)); }
        if let Some(existing) = self.gateways.iter().find(|existing| key(existing) == key(&gateway)) {
            let message = if existing.mode == Mode::Local {
                "This computer is already saved.".to_owned()
            } else {
                format!("“{}” already saves this gateway. Use or edit that connection instead.", existing.label)
            };
            return Err((message, Some(existing.id.clone())));
        }
        if gateway.id.trim().is_empty() { gateway.id = self.fresh_id(&gateway); }
        if gateway.added == 0 { gateway.added = now(); }
        let id = gateway.id.clone();
        self.gateways.push(gateway);
        Ok(id)
    }

    /// Replace the fields of one row, under the same validation and duplicate
    /// rules as an add. Returns the row as it was, so the caller can retire or
    /// re-key the credentials the old target owned.
    pub fn update(&mut self, id: &str, edit: impl FnOnce(&mut Gateway)) -> Result<Gateway, String> {
        let index = self.index_of(id).ok_or("That gateway is no longer saved.")?;
        let previous = self.gateways[index].clone();
        let mut candidate = previous.clone();
        edit(&mut candidate);
        candidate.id = previous.id.clone();
        candidate.added = previous.added;
        candidate.used = previous.used;
        candidate.url = candidate.url.trim().to_owned();
        candidate.tls_ca = candidate.tls_ca.trim().to_owned();
        validate(&candidate)?;
        if let Some(other) = self.gateways.iter().find(|gateway| gateway.id != id && key(gateway) == key(&candidate)) {
            return Err(format!("“{}” already saves this gateway.", other.label));
        }
        self.gateways[index] = candidate;
        Ok(previous)
    }

    pub fn rename(&mut self, id: &str, label: &str) -> Result<(), String> {
        let label = label.trim();
        validate_label(label)?;
        let index = self.index_of(id).ok_or("That gateway is no longer saved.")?;
        if self.label_taken(label, Some(id)) { return Err(format!("“{label}” already names another connection.")); }
        self.gateways[index].label = label.to_owned();
        Ok(())
    }

    /// Drop one row. The active marker is cleared with it; the caller decides
    /// what the live selection becomes.
    pub fn remove(&mut self, id: &str) -> Option<Gateway> {
        let index = self.index_of(id)?;
        let removed = self.gateways.remove(index);
        if self.active.as_deref() == Some(removed.id.as_str()) { self.active = None; }
        Some(removed)
    }

    /// Make one row the live selection, touching nothing else.
    pub fn activate(&mut self, id: &str) -> Result<Gateway, String> {
        let index = self.index_of(id).ok_or("That gateway is no longer saved.")?;
        self.gateways[index].used = Some(now());
        self.active = Some(self.gateways[index].id.clone());
        Ok(self.gateways[index].clone())
    }

    /// Apply an edited live selection to the active row. A target another row
    /// already reaches is refused rather than silently merged, so an edit can
    /// never leave two rows on one machine. Returns the row it names and, when
    /// the active row was retargeted, the row it was before, so the caller can
    /// retire or re-key the credentials the old target owned.
    pub fn follow(&mut self, mode: Mode, url: &str, ssh: &Ssh, tls_ca: &str) -> Result<(Gateway, Option<Gateway>), String> {
        let Some(id) = self.active.clone() else {
            let entry = self.focus(mode, url, ssh, tls_ca)?;
            return Ok((entry, None));
        };
        // Saving edits a row of the same kind. Another kind is another row, so a
        // save can never turn this computer's row into a remote one or an SSH row
        // into a Remote one.
        if self.get(&id).is_some_and(|gateway| gateway.mode != mode) {
            let entry = self.focus(mode, url, ssh, tls_ca)?;
            return Ok((entry, None));
        }
        let probe = Gateway { mode, url: url.trim().to_owned(), ssh: ssh.clone(), tls_ca: tls_ca.trim().to_owned(), ..Default::default() };
        let previous = self.update(&id, |gateway| {
            gateway.mode = probe.mode;
            gateway.url = probe.url.clone();
            gateway.ssh = probe.ssh.clone();
            gateway.tls_ca = probe.tls_ca.clone();
        })?;
        let current = self.get(&id).expect("the edited gateway is present").clone();
        // Compare the text, not the duplicate key: `https://HOST.example` and
        // `https://host.example` are one gateway but two token files, and the old
        // one has to follow the edit.
        let changed = previous.url != current.url;
        Ok((current, changed.then_some(previous)))
    }

    /// Replay only this window's edits on the locked registry. An unchanged row
    /// belongs to disk, including when another window removed it.
    pub fn apply_edits(&mut self, before: &Self, after: &Self) -> Result<(), String> {
        let conflict = "This gateway changed in another window. Reopen Gateways and try again.";
        for old in &before.gateways {
            let next = after.get(&old.id);
            if next == Some(old) { continue; }
            let current = self.get(&old.id).ok_or(conflict)?;
            // A legacy row gets a timestamp independently in each window.
            if current != &(Gateway { added: current.added, used: current.used, ..old.clone() }) {
                return Err(conflict.into());
            }
            if let Some(next) = next {
                self.rename(&old.id, &next.label)?;
                self.update(&old.id, |entry| *entry = next.clone())?;
            } else {
                self.remove(&old.id);
            }
        }
        for row in &after.gateways {
            if before.get(&row.id).is_none() {
                if self.get(&row.id).is_some() { return Err(conflict.into()); }
                self.add(row.clone())?;
            }
        }
        if after.active != before.active {
            self.activate(after.active.as_deref().ok_or(conflict)?)?;
        }
        Ok(())
    }

    /// Version one's `saved` array plus its live selection become the registry.
    /// Entries that no longer validate (or that duplicate an earlier one) are
    /// dropped rather than carried forward broken.
    pub fn migrate(&mut self, legacy: Vec<Gateway>, mode: Mode, url: &str, ssh: &Ssh, tls_ca: &str) {
        for entry in legacy {
            let _ = self.insert(entry);
        }
        let _ = self.follow(mode, url, ssh, tls_ca);
    }

    /// The row with the same target, if any; a caller uses this to keep a token
    /// while the target it belongs to is still saved elsewhere.
    pub fn sharing_target(&self, url: &str, except: Option<&str>) -> Option<&Gateway> {
        let probe = Gateway { mode: Mode::Remote, url: url.trim().to_owned(), ..Default::default() };
        self.gateways.iter().find(|gateway| Some(gateway.id.as_str()) != except && key(gateway) == key(&probe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(label: &str, url: &str) -> Gateway {
        Gateway { label: label.into(), mode: Mode::Remote, url: url.into(), ..Default::default() }
    }

    fn ssh(label: &str, target: &str) -> Gateway {
        Gateway { label: label.into(), mode: Mode::Ssh, ssh: Ssh { host: target.into(), ..Default::default() }, ..Default::default() }
    }

    #[test]
    fn a_version_one_file_becomes_one_row_per_gateway_and_one_active_row() {
        let mut registry = Registry::default();
        registry.migrate(vec![remote("Work", "https://work.example"), ssh("Builder", "builder.example:2222")],
            Mode::Remote, "https://work.example/", &Ssh::default(), "");
        assert_eq!(registry.gateways.len(), 2, "the live selection is already in the saved list");
        assert_eq!(registry.active().unwrap().label, "Work", "the trailing slash does not make a second row");
        assert!(registry.gateways.iter().all(|gateway| !gateway.id.trim().is_empty()));
        assert_ne!(registry.gateways[0].id, registry.gateways[1].id, "ids are unique");
    }

    #[test]
    fn a_live_selection_that_was_never_saved_is_added_once() {
        let mut registry = Registry::default();
        registry.migrate(vec![], Mode::Remote, "https://lab.example", &Ssh::default(), "");
        assert_eq!(registry.gateways.len(), 1);
        registry.migrate(vec![], Mode::Remote, "https://lab.example", &Ssh::default(), "");
        assert_eq!(registry.gateways.len(), 1, "reloading does not duplicate the selection");
        assert_eq!(registry.active().unwrap().url, "https://lab.example");
    }

    #[test]
    fn duplicates_are_refused_by_the_hermes_keys_not_by_label() {
        let mut registry = Registry::default();
        registry.add(remote("Work", "https://work.example/mercury")).unwrap();
        let (message, existing) = registry.insert(remote("Other", "HTTPS://WORK.example/mercury/")).unwrap_err();
        assert!(message.contains("Work"), "{message}");
        assert!(existing.is_some(), "the caller can offer the row it collided with");
        assert_eq!(registry.gateways.len(), 1);
        registry.add(remote("Lower path", "https://work.example/Mercury")).unwrap();
        assert_eq!(registry.gateways.len(), 2, "a case-sensitive path is a different gateway");
        registry.add(remote("First computer", "http://127.0.0.1:3000")).unwrap();
        let (message, _) = registry.insert(remote("Second computer", "http://127.0.0.1:3000/")).unwrap_err();
        assert!(message.contains("First computer"), "{message}");
        assert_eq!(registry.gateways.len(), 3);
        assert!(registry.insert(Gateway { mode: Mode::Local, ..Default::default() }).is_ok(), "the first local entry is saved");
        let (message, _) = registry.insert(Gateway { label: "Home".into(), mode: Mode::Local, ..Default::default() }).unwrap_err();
        assert!(message.contains("already saved"), "{message}");
    }

    #[test]
    fn an_ssh_host_and_its_explicit_default_port_are_one_machine() {
        let mut registry = Registry::default();
        registry.add(ssh("Box", "box")).unwrap();
        assert!(registry.insert(ssh("Box again", "Box:22")).is_err());
        assert!(registry.insert(ssh("Box uppercase", "BOX")).is_err());
        registry.add(ssh("Elsewhere", "box:2222")).unwrap();
        registry.add(Gateway { label: "Someone".into(), mode: Mode::Ssh, ssh: Ssh { host: "box".into(), user: "deploy".into(), ..Default::default() }, ..Default::default() }).unwrap();
        assert_eq!(registry.gateways.len(), 3);
    }

    #[test]
    fn saving_without_a_name_names_the_row_after_what_it_reaches() {
        let mut registry = Registry::default();
        let id = registry.add(Gateway { mode: Mode::Remote, url: "https://lab.example:8443/mercury".into(), ..Default::default() }).unwrap();
        assert_eq!(registry.get(&id).unwrap().label, "lab.example:8443");
        let second = registry.add(ssh("", "box")).unwrap();
        assert_eq!(registry.get(&second).unwrap().label, "box:22");
    }

    #[test]
    fn a_broken_row_never_reaches_the_list() {
        let mut registry = Registry::default();
        for (label, url, why) in [
            ("No scheme", "work.example", "not a URL a gateway can be reached at"),
            ("Wrong scheme", "ftp://work.example", "http:// or https://"),
            ("Spaces", "https://work example", "cannot contain spaces"),
            ("Empty", "", "Enter a remote URL"),
        ] {
            let error = registry.add(remote(label, url)).unwrap_err();
            assert!(error.contains(why), "{label}: {error}");
        }
        assert!(registry.add(remote(&"x".repeat(MAX_LABEL + 1), "https://work.example")).is_err());
        assert!(registry.add(remote("Port", "https://work.example:99999999")).is_err());
        assert!(registry.gateways.is_empty());
        let mut registry = Registry::default();
        assert!(registry.add(ssh("Port", "box:70000")).is_err());
        assert!(registry.add(ssh("Space", "bo x")).is_err());
        assert!(registry.add(ssh("No host", ":22")).is_err());
    }

    #[test]
    fn a_name_is_trimmed_and_renamed_once_and_cannot_be_shared() {
        let mut registry = Registry::default();
        let first = registry.add(remote("Work", "https://work.example")).unwrap();
        let second = registry.add(remote("Home", "https://home.example")).unwrap();
        registry.rename(&first, "  Lab  ").unwrap();
        assert_eq!(registry.get(&first).unwrap().label, "Lab");
        assert!(registry.rename(&second, "lab").is_err(), "names compare case-insensitively");
        assert!(registry.rename(&second, "   ").is_err());
        assert_eq!(registry.get(&second).unwrap().label, "Home");
        assert!(registry.rename("missing", "X").is_err());
    }

    #[test]
    fn removing_a_row_clears_the_active_marker_and_returns_what_it_reached() {
        let mut registry = Registry::default();
        let work = registry.add(remote("Work", "https://work.example")).unwrap();
        let home = registry.add(remote("Home", "https://home.example")).unwrap();
        registry.activate(&work).unwrap();
        let removed = registry.remove(&work).unwrap();
        assert_eq!(removed.url, "https://work.example", "the caller deletes this row's token");
        assert!(registry.active.is_none());
        assert_eq!(registry.gateways.len(), 1);
        assert_eq!(registry.active, None);
        assert!(registry.remove(&work).is_none(), "removing twice is not an error");
        assert_eq!(registry.gateways[0].id, home);
    }

    #[test]
    fn editing_a_row_refuses_to_take_another_rows_target() {
        let mut registry = Registry::default();
        let work = registry.add(remote("Work", "https://work.example")).unwrap();
        registry.add(remote("Home", "https://home.example")).unwrap();
        let previous = registry.update(&work, |gateway| gateway.url = "https://home.example".into()).unwrap_err();
        assert!(previous.contains("Home"), "{previous}");
        let previous = registry.update(&work, |gateway| gateway.url = "https://work.example/mercury".into()).unwrap();
        assert_eq!(previous.url, "https://work.example");
        assert_eq!(registry.get(&work).unwrap().url, "https://work.example/mercury");
        assert_eq!(registry.get(&work).unwrap().id, work, "the id survives an edit");
    }

    #[test]
    fn following_the_live_selection_keeps_one_row_per_target() {
        let mut registry = Registry::default();
        registry.migrate(vec![remote("Work", "https://work.example")], Mode::Remote, "https://work.example", &Ssh::default(), "");
        let work = registry.active().unwrap().id.clone();
        let (current, previous) = registry.follow(Mode::Remote, "https://lab.example", &Ssh::default(), "").unwrap();
        assert_eq!(current.id, work, "the active row follows the selection instead of copying it");
        assert_eq!(current.url, "https://lab.example");
        assert_eq!(previous.unwrap().url, "https://work.example", "the caller re-keys the token it owned");
        assert_eq!(registry.gateways.len(), 1);
        let (ssh_entry, _) = registry.follow(Mode::Ssh, "", &Ssh { host: "box".into(), ..Default::default() }, "").unwrap();
        assert_eq!(ssh_entry.label, "box:22", "a new target becomes a new, named row");
        assert_eq!(registry.gateways.len(), 2);
        assert_eq!(registry.active().unwrap().mode, Mode::Ssh);
    }

    #[test]
    fn saving_another_kind_of_gateway_never_rewrites_the_row_in_use() {
        let mut registry = Registry::default();
        registry.migrate(vec![], Mode::Local, "", &Ssh::default(), "");
        let local = registry.active().unwrap().id.clone();
        let (row, previous) = registry.follow(Mode::Remote, "https://lab.example", &Ssh::default(), "").unwrap();
        assert_eq!(row.mode, Mode::Remote);
        assert!(previous.is_none());
        assert_eq!(registry.get(&local).unwrap().mode, Mode::Local, "this computer keeps its own row");
        assert_eq!(registry.gateways.len(), 2);
    }

    #[test]
    fn a_retargeted_row_does_not_block_a_new_row_for_its_old_target() {
        let mut registry = Registry::default();
        let work = registry.add(remote("Work", "https://work.example")).unwrap();
        registry.activate(&work).unwrap();
        registry.follow(Mode::Remote, "https://home.example", &Ssh::default(), "").unwrap();
        let again = registry.add(remote("Work again", "https://work.example")).unwrap();
        assert_ne!(again, work, "ids stay unique after a retarget");
        assert_eq!(registry.gateways.len(), 2);
        registry.remove(&work).unwrap();
        assert_eq!(registry.gateways.len(), 1);
        assert_eq!(registry.gateways[0].label, "Work again");
    }

    #[test]
    fn ssh_users_are_case_sensitive_but_hosts_are_not() {
        let mut registry = Registry::default();
        registry.add(Gateway { label: "Deploy".into(), mode: Mode::Ssh, ssh: Ssh { host: "Box".into(), user: "Deploy".into(), ..Default::default() }, ..Default::default() }).unwrap();
        registry.add(Gateway { label: "deploy".into(), mode: Mode::Ssh, ssh: Ssh { host: "box".into(), user: "deploy".into(), ..Default::default() }, ..Default::default() }).unwrap();
        assert_eq!(registry.gateways.len(), 2, "Deploy and deploy can be different accounts on one server");
        assert!(registry.insert(Gateway { mode: Mode::Ssh, ssh: Ssh { host: "BOX".into(), user: "Deploy".into(), ..Default::default() }, ..Default::default() }).is_err(), "the hostname is case folded");
    }

    #[test]
    fn rows_survive_the_settings_file_round_trip() {
        let mut registry = Registry::default();
        registry.add(remote("Work", "https://work.example")).unwrap();
        registry.add(ssh("Box", "box")).unwrap();
        let second = registry.gateways[1].id.clone();
        registry.activate(&second).unwrap();
        let bytes = serde_json::to_vec(&registry).unwrap();
        let read: Registry = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read, registry);
    }

    #[test]
    fn a_version_one_saved_array_still_reads() {
        let stored = serde_json::json!({"saved": [{"name": "Work", "mode": "remote", "url": "https://work.example"}]});
        let read: Vec<Gateway> = serde_json::from_value(stored["saved"].clone()).unwrap();
        assert_eq!(read[0].label, "Work");
        assert_eq!(read[0].url, "https://work.example");
        assert!(read[0].id.is_empty(), "the migration assigns the id");
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    fn remote(label: &str, url: &str) -> Gateway {
        Gateway { label: label.into(), mode: Mode::Remote, url: url.into(), ..Default::default() }
    }

    #[test]
    fn a_label_may_be_sixty_four_characters_and_no_more() {
        let mut registry = Registry::default();
        registry.add(remote(&"x".repeat(MAX_LABEL), "https://a.example")).unwrap();
        let error = registry.add(remote(&"y".repeat(MAX_LABEL + 1), "https://b.example")).unwrap_err();
        assert!(error.contains("64"), "{error}");
        assert_eq!(registry.gateways[0].label.chars().count(), MAX_LABEL);
    }

    #[test]
    fn the_ssh_port_range_is_inclusive() {
        let mut registry = Registry::default();
        registry.add(Gateway { label: "Top".into(), mode: Mode::Ssh, ssh: Ssh { host: "box".into(), port: "65535".into(), ..Default::default() }, ..Default::default() }).unwrap();
        let error = registry.add(Gateway { label: "Over".into(), mode: Mode::Ssh, ssh: Ssh { host: "box".into(), port: "65536".into(), ..Default::default() }, ..Default::default() }).unwrap_err();
        assert!(error.contains("65535"), "{error}");
        registry.add(Gateway { label: "Low".into(), mode: Mode::Ssh, ssh: Ssh { host: "box".into(), port: "1".into(), ..Default::default() }, ..Default::default() }).unwrap();
    }

    #[test]
    fn a_target_shared_by_a_hand_edited_duplicate_is_found() {
        let work = |id: &str| Gateway { id: id.into(), label: id.into(), mode: Mode::Remote, url: "https://work.example".into(), ..Default::default() };
        let registry = Registry { gateways: vec![work("one"), work("two")], active: None };
        assert_eq!(registry.sharing_target("https://work.example/", None).map(|row| row.id.as_str()), Some("one"));
        assert_eq!(registry.sharing_target("https://work.example", Some("one")).map(|row| row.id.as_str()), Some("two"));
        assert!(registry.sharing_target("https://other.example", None).is_none());
    }

    #[test]
    fn a_cloud_row_without_a_url_names_itself() {
        let mut cloud = Gateway { mode: Mode::Cloud, ..Default::default() };
        assert_eq!(cloud.target(), "Hermes Cloud");
        assert_eq!(Registry::default_label(&cloud), "Hermes Cloud");
        cloud.url = "https://cloud.example".into();
        assert_eq!(cloud.target(), "https://cloud.example");
        assert_eq!(Registry::default_label(&cloud), "cloud.example");
    }

    #[test]
    fn a_stale_rename_preserves_the_saved_gateways_timestamps() {
        let mut disk = Registry::default();
        let id = disk.add(remote("Work", "https://work.example")).unwrap();
        let before = disk.clone();
        let mut edited = before.clone();
        edited.rename(&id, "Office").unwrap();

        // Two windows can migrate the same legacy row at different times.
        disk.gateways[0].added = 12;
        disk.activate(&id).unwrap();
        let used = disk.get(&id).unwrap().used.unwrap();
        disk.apply_edits(&before, &edited).unwrap();
        let current = disk.active().unwrap();
        assert_eq!(current.label, "Office");
        assert_eq!(current.added, 12);
        assert_eq!(current.used, Some(used));
    }

    #[test]
    fn timestamps_are_epoch_seconds_and_an_existing_added_time_survives() {
        let mut registry = Registry::default();
        let work = registry.add(remote("Work", "https://work.example")).unwrap();
        assert!(registry.get(&work).unwrap().added > 1_600_000_000, "{}", registry.get(&work).unwrap().added);
        let mut older = remote("Older", "https://older.example");
        older.added = 12;
        let older = registry.add(older).unwrap();
        assert_eq!(registry.get(&older).unwrap().added, 12, "a recorded time is not replaced");
        registry.activate(&older).unwrap();
        assert!(registry.get(&older).unwrap().used.unwrap() > 1_600_000_000);
    }

    #[test]
    fn editing_and_adopting_keep_the_ssh_details_and_ca_they_name() {
        let mut registry = Registry::default();
        let work = registry.add(remote("Work", "https://work.example")).unwrap();
        registry.activate(&work).unwrap();
        registry.follow(Mode::Remote, "https://work.example", &Ssh { host: "box".into(), ..Default::default() }, "/tmp/ca.pem").unwrap();
        assert_eq!(registry.get(&work).unwrap().ssh.host, "box");
        assert_eq!(registry.get(&work).unwrap().tls_ca, "/tmp/ca.pem");
        let mut other = remote("Other", "https://other.example");
        other.tls_ca.clear();
        registry.add(other).unwrap();
        registry.focus(Mode::Remote, "https://other.example", &Ssh::default(), "/tmp/other.pem").unwrap();
        assert_eq!(registry.get(&registry.active.clone().unwrap()).unwrap().tls_ca, "/tmp/other.pem", "a switch carries the row's own CA");
    }
}
