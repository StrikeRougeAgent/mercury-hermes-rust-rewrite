//! Optional computer-use backend lifecycle: one cached driver per computer-use session, retired
//! after its profile's Bot Desktop idle window, when its last viewer closes, or on shutdown.
//!
//! The route a session drives is stated by the caller, never inferred from punctuation in the
//! session or task name, so a bot screen named `case#12` keeps the screen's idle window and a
//! user-controlled device stays connected. A call holds its session's place from admission to
//! return: an idle sweep or a final viewer close never retires a driver mid-call; the retirement
//! runs once the call settles, under the profile the session was installed from.
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

/// Which computer a computer-use session drives.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    /// The bot's own screen, governed by its profile's idle window.
    Screen,
    /// The user's own computer, reached through a device task. Its own watchdog ends it; this
    /// machine's screen window never applies.
    Device(String),
}

impl Route {
    /// The session part of the registry key: `id` for a screen, `id#task` for a device.
    pub fn scoped(&self, session: &str) -> String {
        match self {
            Route::Screen => session.to_owned(),
            Route::Device(task) => format!("{session}#{task}"),
        }
    }

    pub fn device(&self) -> bool { matches!(self, Route::Device(_)) }
}

/// One session's live driver. `stop` runs under the profile the session was installed from.
pub trait Driver: Send + Sync {
    fn stop(&self, profile: &Path);
}

struct Entry {
    session: String,
    route: Route,
    profile: PathBuf,
    driver: Arc<dyn Driver>,
    idle_limit: f64,
    last_used: f64,
    in_flight: usize,
    viewers: usize,
    pending_stop: bool,
}

impl Entry {
    fn screen(&self) -> bool { !self.route.device() }
    fn idle_due(&self, now: f64) -> bool { self.idle_limit > 0.0 && now - self.last_used >= self.idle_limit }
}

type Clock = dyn Fn() -> f64 + Send + Sync;

/// The cached computer-use drivers, keyed by session, route and profile.
pub struct Backends {
    entries: Mutex<BTreeMap<String, Entry>>,
    clock: Box<Clock>,
}

fn system_seconds() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn scope_key(session: &str, route: &Route, profile: &Path) -> String {
    format!("{}@{}", route.scoped(session), profile.display())
}

/// The entry to remove for `key`, and whether its driver is now unused by every other entry (the
/// same `Arc` may back several sessions of one profile, so only the last one stops it).
fn retire_locked(entries: &mut BTreeMap<String, Entry>, key: &str) -> Option<(Arc<dyn Driver>, PathBuf)> {
    let entry = entries.remove(key)?;
    let shared = entries.values().any(|other| Arc::ptr_eq(&other.driver, &entry.driver));
    (!shared).then_some((entry.driver, entry.profile))
}

fn stop(retired: Option<(Arc<dyn Driver>, PathBuf)>) {
    if let Some((driver, profile)) = retired {
        driver.stop(&profile);
    }
}

impl Backends {
    /// A registry on the system clock.
    pub fn new() -> Self { Self { entries: Mutex::new(BTreeMap::new()), clock: Box::new(system_seconds) } }

    /// A registry on a supplied clock, in seconds.
    pub fn at(clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self { entries: Mutex::new(BTreeMap::new()), clock: Box::new(clock) }
    }

    fn now(&self) -> f64 { (self.clock)() }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Entry>> { self.entries.lock().unwrap() }

    /// Record the driver for one session unless it already has one; returns the cached driver. A
    /// bot-screen session's idle window is the profile's (`idle_limit`, seconds; 0 = never); a
    /// user-device session has none.
    pub fn install(&self, session: &str, route: Route, profile: &Path, idle_limit: f64, driver: Arc<dyn Driver>) -> Arc<dyn Driver> {
        let mut entries = self.lock();
        let key = scope_key(session, &route, profile);
        if let Some(entry) = entries.get(&key) {
            return entry.driver.clone();
        }
        let idle_limit = if route.device() { 0.0 } else { idle_limit };
        entries.insert(key, Entry {
            session: session.to_owned(),
            route,
            profile: profile.to_owned(),
            driver: driver.clone(),
            idle_limit,
            last_used: self.now(),
            in_flight: 0,
            viewers: 0,
            pending_stop: false,
        });
        driver
    }

    /// Admit one call on a live session. The guard holds the session until it drops, so an idle
    /// sweep or a viewer close during the call defers retirement to the guard's drop.
    pub fn call(&self, session: &str, route: &Route, profile: &Path) -> Option<Call<'_>> {
        let mut entries = self.lock();
        let key = scope_key(session, route, profile);
        let entry = entries.get_mut(&key)?;
        entry.in_flight += 1;
        entry.last_used = self.now();
        Some(Call { backends: self, key })
    }

    /// A viewer attached: it is use, and it cancels any idle stop that was waiting.
    pub fn reopen_viewer(&self, session: &str) -> usize {
        let mut entries = self.lock();
        let now = self.now();
        let mut found = 0;
        for entry in entries.values_mut().filter(|entry| entry.session == session) {
            entry.viewers += 1;
            entry.last_used = now;
            entry.pending_stop = false;
            found += 1;
        }
        found
    }

    /// The final viewer closed: a bot-owned driver retires now, or as soon as its running call
    /// settles. A user-controlled device stays connected.
    pub fn close_viewer(&self, session: &str) -> usize {
        let now = self.now();
        let mut retire = Vec::new();
        let mut found = 0;
        {
            let mut entries = self.lock();
            for (key, entry) in entries.iter_mut().filter(|(_, entry)| entry.session == session) {
                found += 1;
                if !entry.screen() {
                    entry.last_used = now;
                    continue;
                }
                entry.viewers = entry.viewers.saturating_sub(1);
                if entry.viewers == 0 {
                    if entry.in_flight > 0 {
                        entry.pending_stop = true;
                    } else {
                        retire.push(key.clone());
                    }
                }
            }
            for key in &retire {
                stop(retire_locked(&mut entries, key));
            }
        }
        found
    }

    /// Retire every screen driver idle past its own profile's window. A driver with a call in
    /// flight is marked and retired when that call settles; a user device is never due.
    pub fn sweep(&self) -> Vec<String> {
        let now = self.now();
        let mut released = Vec::new();
        {
            let mut entries = self.lock();
            for (key, entry) in entries.iter_mut() {
                // Only a screen gets a positive window (a device's is forced to 0), so a due
                // entry is always a bot-owned screen.
                if entry.viewers > 0 || !entry.idle_due(now) {
                    continue;
                }
                if entry.in_flight > 0 {
                    entry.pending_stop = true;
                } else {
                    released.push(key.clone());
                }
            }
            for key in &released {
                stop(retire_locked(&mut entries, key));
            }
        }
        released
    }

    /// Stop every cached driver now (process shutdown). Each runs under its own profile.
    pub fn shutdown(&self) {
        let mut retired = Vec::new();
        {
            let mut entries = self.lock();
            for key in entries.keys().cloned().collect::<Vec<_>>() {
                if let Some(found) = retire_locked(&mut entries, &key) {
                    retired.push(found);
                }
            }
        }
        for found in retired {
            stop(Some(found));
        }
    }
}

/// One admitted call. Dropping it updates the session's last use and runs any retirement that was
/// waiting for it, under the profile the session was installed from.
pub struct Call<'a> {
    backends: &'a Backends,
    key: String,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let mut retire = None;
        {
            let mut entries = self.backends.lock();
            let now = self.backends.now();
            let Some(entry) = entries.get_mut(&self.key) else { return };
            // Judged on the idle time behind this call, before the settlement stamps a fresh use.
            let idle = entry.idle_due(now);
            entry.in_flight = entry.in_flight.saturating_sub(1);
            entry.last_used = now;
            let due = entry.in_flight == 0 && entry.viewers == 0 && (entry.pending_stop || idle);
            if due {
                retire = retire_locked(&mut entries, &self.key);
            }
        }
        stop(retire);
    }
}

#[cfg(test)]
mod tests;
