//! The optional computer-use backend (engine feature `computer-use`, default on): one cached
//! driver per session drives this profile's bot screen through its RFB socket while the agent
//! holds the screen lease. A session whose screen is unused past the profile's
//! `bot_desktop.idle_stop_minutes` window, whose last viewer closed, or whose process is shutting
//! down is retired through [`mercury_computer_use_plugin`]; a call in flight is never retired
//! mid-call and a viewer attaching cancels a pending stop.
//!
//! The plugin is optional: with the feature off the tool is not advertised and no backend exists.
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use mercury_computer_use_plugin::{Backends, Driver, Route};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use crate::bot_desktop::{self, Desktop, lease};

pub const TOOL: &str = "computer_use";
const DEFAULT_IDLE_STOP_MINUTES: f64 = 30.0;
const MAX_TEXT: usize = 1000;
const SWEEP_SECONDS: u64 = 60;

/// OpenAI-compatible schema for the `computer_use` tool.
pub fn spec() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,
        "description":"Drive this profile's bot screen while the agent holds it: capture a JPEG screenshot, click a point, type ASCII text or press a named key. Every action is refused while a person holds the screen, and an unused session retires the screen after the profile's bot_desktop.idle_stop_minutes window.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "action":{"type":"string","enum":["capture","click","type","key"],"description":"capture, click, type or key"},
            "x":{"type":"integer","minimum":0,"maximum":8191,"description":"click: column in screen pixels"},
            "y":{"type":"integer","minimum":0,"maximum":8191,"description":"click: row in screen pixels"},
            "button":{"type":"string","enum":["left","right","middle"],"description":"click: mouse button, left by default"},
            "text":{"type":"string","maxLength":1000,"description":"type: printable ASCII text"},
            "key":{"type":"string","enum":["enter","tab","escape","backspace","delete","up","down","left","right","home","end"],"description":"key: named key to press"}
        },"required":["action"]}
    }})
}

/// Whether an action changes the screen (capture only reads it).
pub fn mutates(args: &Value) -> bool { args["action"].as_str() != Some("capture") }

/// Seconds this profile's bot screen may stay unused by a computer-use session before the
/// session retires it: `bot_desktop.idle_stop_minutes` in `config.yaml` (default 30; 0, a
/// negative number, infinity or NaN means never, and an unreadable value uses the default).
pub fn idle_stop_seconds(profile: &Path) -> f64 {
    let minutes = std::fs::read(profile.join("config.yaml"))
        .ok()
        .and_then(|bytes| serde_yaml::from_slice::<serde_yaml::Value>(&bytes).ok())
        .and_then(|settings| {
            let value = &settings["bot_desktop"]["idle_stop_minutes"];
            value.as_f64().or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        })
        .unwrap_or(DEFAULT_IDLE_STOP_MINUTES);
    let seconds = minutes * 60.0;
    if seconds.is_finite() && seconds > 0.0 { seconds } else { 0.0 }
}

/// The profile's bot-owned driver: a session's retirement stops this profile's bot screen.
struct ScreenDriver;
impl Driver for ScreenDriver {
    fn stop(&self, profile: &Path) {
        // A person holding the screen may be typing a credential: their screen is never retired.
        if lease::get(profile).human() { return; }
        let _ = Desktop::new(profile, "").stop();
    }
}

struct State {
    backends: Backends,
    drivers: Mutex<BTreeMap<PathBuf, Arc<dyn Driver>>>,
}

fn state() -> &'static State {
    static STATE: OnceLock<State> = OnceLock::new();
    STATE.get_or_init(|| State { backends: Backends::new(), drivers: Mutex::new(BTreeMap::new()) })
}

/// The one shared driver for each profile, so sessions of one profile share its bot screen.
fn driver(profile: &Path) -> Arc<dyn Driver> {
    let mut drivers = state().drivers.lock().unwrap();
    drivers.entry(profile.to_owned()).or_insert_with(|| Arc::new(ScreenDriver)).clone()
}

/// One process-wide sweep loop that retires idle sessions. The loop sleeps between sweeps, so the
/// spawn and the sleep are an OS boundary no fixture can watch.
#[cfg_attr(test, mutants::skip)]
fn sweeper_once() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let _ = STARTED.get_or_init(|| {
        if let Err(error) = std::thread::Builder::new().name("computer-use-idle".into()).spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(SWEEP_SECONDS));
            state().backends.sweep();
        }) {
            eprintln!("computer_use idle sweep thread failed to start: {error}");
        }
    });
}

/// A viewer attached to `session`: it is use, and a pending idle stop is cancelled. Returns how
/// many cached routes of the session it reopened.
pub fn viewer_opened(session: &str) -> usize { state().backends.reopen_viewer(session) }

/// The last viewer closed `session`: retire its bot-owned driver now, or once its call settles.
/// Returns how many cached routes of the session it found.
pub fn viewer_closed(session: &str) -> usize { state().backends.close_viewer(session) }

#[cfg(test)]
fn backends() -> &'static Backends { &state().backends }

/// Run one `computer_use` action under the session's cached backend.
pub fn invoke(args: &Value, profile: &Path, session: Option<&str>) -> Result<Value> {
    let action = args["action"].as_str().unwrap_or_default();
    ensure!(!lease::get(profile).human(), "A human holds the screen; computer use is refused");
    let session = session.unwrap_or("");
    let backends = &state().backends;
    backends.install(session, Route::Screen, profile, idle_stop_seconds(profile), driver(profile));
    let _call = backends.call(session, &Route::Screen, profile).context("computer use session is not installed")?;
    sweeper_once();
    let desktop = Desktop::new(profile, "");
    match action {
        "capture" => capture(&desktop),
        "click" => click(&desktop, args),
        "type" => type_text(&desktop, args),
        "key" => key(&desktop, args),
        other => bail!("Unknown computer_use action: {other}"),
    }
}

fn capture(desktop: &Desktop) -> Result<Value> {
    let jpeg = desktop.screenshot()?.context("The bot screen is not running or is held by a person")?;
    let image = base64::engine::general_purpose::STANDARD.encode(&jpeg);
    Ok(json!({"ok":true,"action":"capture","mime":"image/jpeg","image":format!("data:image/jpeg;base64,{image}")}))
}

fn point(args: &Value) -> Result<(u16, u16)> {
    let x = args["x"].as_u64().context("click needs x as a screen column")?;
    let y = args["y"].as_u64().context("click needs y as a screen row")?;
    ensure!(x <= u64::from(u16::MAX) && y <= u64::from(u16::MAX), "click point is outside the screen");
    Ok((x as u16, y as u16))
}

fn button(args: &Value) -> Result<u8> {
    match args["button"].as_str().unwrap_or("left") {
        "left" => Ok(1),
        "middle" => Ok(2),
        "right" => Ok(4),
        other => bail!("Unknown mouse button: {other}"),
    }
}

fn click(desktop: &Desktop, args: &Value) -> Result<Value> {
    let (x, y) = point(args)?;
    let mask = button(args)?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&bot_desktop::rfb::pointer(0, x, y));
    bytes.extend_from_slice(&bot_desktop::rfb::pointer(mask, x, y));
    bytes.extend_from_slice(&bot_desktop::rfb::pointer(0, x, y));
    desktop.send_input(&bytes)?;
    Ok(json!({"ok":true,"action":"click","x":x,"y":y}))
}

fn keycode(name: &str) -> Result<u32> {
    Ok(match name {
        "enter" => 0xff0d,
        "tab" => 0xff09,
        "escape" => 0xff1b,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "up" => 0xff52,
        "down" => 0xff54,
        "left" => 0xff51,
        "right" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        other => bail!("Unknown key: {other}"),
    })
}

fn keysym(character: char) -> Result<u32> {
    match character {
        '\n' => Ok(0xff0d),
        '\t' => Ok(0xff09),
        c if (' '..='~').contains(&c) => Ok(c as u32),
        other => bail!("type supports printable ASCII only, not {other:?}"),
    }
}

fn type_text(desktop: &Desktop, args: &Value) -> Result<Value> {
    let text = args["text"].as_str().context("type needs text")?;
    ensure!(!text.is_empty() && text.chars().count() <= MAX_TEXT, "type needs 1 to {MAX_TEXT} characters");
    let mut bytes = Vec::new();
    for character in text.chars() {
        let symbol = keysym(character)?;
        bytes.extend_from_slice(&bot_desktop::rfb::key(true, symbol));
        bytes.extend_from_slice(&bot_desktop::rfb::key(false, symbol));
    }
    desktop.send_input(&bytes)?;
    Ok(json!({"ok":true,"action":"type","characters":text.chars().count()}))
}

fn key(desktop: &Desktop, args: &Value) -> Result<Value> {
    let name = args["key"].as_str().context("key needs a named key")?;
    let symbol = keycode(name)?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&bot_desktop::rfb::key(true, symbol));
    bytes.extend_from_slice(&bot_desktop::rfb::key(false, symbol));
    desktop.send_input(&bytes)?;
    Ok(json!({"ok":true,"action":"key","key":name}))
}

#[cfg(test)]
mod tests;
