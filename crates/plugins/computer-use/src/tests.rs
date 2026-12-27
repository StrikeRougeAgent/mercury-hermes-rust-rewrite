use super::*;
use std::{path::PathBuf, sync::Mutex};

struct Fake {
    label: &'static str,
    stops: Mutex<Vec<(String, PathBuf)>>,
}

impl Fake {
    fn new(label: &'static str) -> Arc<Self> { Arc::new(Self { label, stops: Mutex::new(Vec::new()) }) }
    fn stopped(&self) -> bool { !self.stops.lock().unwrap().is_empty() }
    fn stops(&self) -> Vec<(String, PathBuf)> { self.stops.lock().unwrap().clone() }
}

impl Driver for Fake {
    fn stop(&self, profile: &Path) { self.stops.lock().unwrap().push((self.label.to_owned(), profile.to_owned())); }
}

fn at(now: f64) -> (Arc<Mutex<f64>>, Backends) {
    let clock = Arc::new(Mutex::new(now));
    let reading = clock.clone();
    (clock, Backends::at(move || *reading.lock().unwrap()))
}

fn set(clock: &Mutex<f64>, now: f64) { *clock.lock().unwrap() = now; }

fn screen() -> Route { Route::Screen }

#[test]
fn an_unused_screen_is_released_at_its_window_and_the_old_driver_stops() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let first = Fake::new("first");
    let installed = backends.install("s1", screen(), profile, 60.0, first.clone());
    let cached = backends.install("s1", screen(), profile, 60.0, Fake::new("second"));
    assert!(Arc::ptr_eq(&installed, &cached), "a second install keeps the cached driver");
    set(&clock, 1059.0);
    assert!(backends.sweep().is_empty(), "a second past the window is not due");
    assert!(!first.stopped());
    set(&clock, 1060.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(first.stops(), vec![("first".to_owned(), PathBuf::from("/profiles/alpha"))]);
    assert!(backends.sweep().is_empty(), "a released session is gone");
    let next = Fake::new("next");
    backends.install("s1", screen(), profile, 60.0, next.clone());
    assert!(!next.stopped(), "the next call starts a fresh driver");
    assert!(first.stopped(), "the old driver stays stopped");
}

#[test]
fn a_zero_window_never_releases_a_screen() {
    let (clock, backends) = at(0.0);
    let driver = Fake::new("forever");
    backends.install("s1", screen(), Path::new("/profiles/alpha"), 0.0, driver.clone());
    set(&clock, 1_000_000.0);
    assert!(backends.sweep().is_empty(), "0 means never");
    assert!(!driver.stopped());
}

#[test]
fn each_call_restarts_the_idle_window() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    set(&clock, 1050.0);
    {
        let call = backends.call("s1", &screen(), profile).expect("live session");
        assert!(!driver.stopped(), "admission is use");
        drop(call);
    }
    set(&clock, 1061.0);
    assert!(backends.sweep().is_empty(), "measured from the last call, not admission of the first");
    assert!(!driver.stopped());
    set(&clock, 1110.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/alpha".to_owned()]);
    assert_eq!(driver.stops(), vec![("driver".to_owned(), profile.to_owned())]);
}

#[test]
fn each_profile_keeps_its_own_idle_window() {
    let (clock, backends) = at(1000.0);
    let kept = Fake::new("kept");
    let gone = Fake::new("gone");
    backends.install("s1", screen(), Path::new("/profiles/off"), 0.0, kept.clone());
    backends.install("s1", screen(), Path::new("/profiles/short"), 60.0, gone.clone());
    set(&clock, 4600.0);
    let released = backends.sweep();
    assert_eq!(released, vec!["s1@/profiles/short".to_owned()]);
    assert!(!kept.stopped(), "the off profile's window never expires");
    assert_eq!(gone.stops(), vec![("gone".to_owned(), PathBuf::from("/profiles/short"))]);
}

#[test]
fn teardown_runs_under_the_profile_the_session_was_installed_from() {
    let (clock, backends) = at(1000.0);
    let driver = Fake::new("driver");
    backends.install("s1", screen(), Path::new("/profiles/other"), 60.0, driver.clone());
    // Another profile is installed later and is the only one the sweep could confuse it with.
    backends.install("s2", screen(), Path::new("/profiles/main"), 0.0, Fake::new("other"));
    set(&clock, 4600.0);
    assert_eq!(backends.sweep(), vec!["s1@/profiles/other".to_owned()]);
    assert_eq!(driver.stops(), vec![("driver".to_owned(), PathBuf::from("/profiles/other"))]);
}

#[test]
fn a_call_running_past_the_window_is_retired_once_it_settles_and_the_final_viewer_closed() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    let call = backends.call("s1", &screen(), profile).expect("live session");
    set(&clock, 5000.0);
    assert!(backends.sweep().is_empty(), "an in-flight call is use, not idleness");
    assert!(!driver.stopped(), "never retired mid-call");
    assert_eq!(backends.close_viewer("s1"), 1);
    assert!(!driver.stopped(), "the call still holds the session");
    drop(call);
    assert_eq!(driver.stops(), vec![("driver".to_owned(), profile.to_owned())]);
    assert!(backends.sweep().is_empty(), "already retired");
}

#[test]
fn reopening_a_viewer_cancels_a_pending_idle_stop() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    let call = backends.call("s1", &screen(), profile).expect("live session");
    set(&clock, 5000.0);
    assert!(backends.sweep().is_empty(), "the sweep waits for the call");
    assert_eq!(backends.reopen_viewer("s1"), 1, "a viewer attached");
    drop(call);
    assert!(!driver.stopped(), "reopening the viewer cancelled the pending stop");

    // The viewer's own close then retires the driver straight away.
    assert_eq!(backends.close_viewer("s1"), 1);
    assert_eq!(driver.stops(), vec![("driver".to_owned(), profile.to_owned())]);
}

#[test]
fn a_final_viewer_close_retires_immediately_without_a_running_call() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    assert_eq!(backends.reopen_viewer("s1"), 1);
    assert_eq!(backends.reopen_viewer("s1"), 1, "a second viewer");
    set(&clock, 1005.0);
    assert_eq!(backends.close_viewer("s1"), 1, "one viewer left");
    assert!(!driver.stopped(), "another viewer is still attached");
    assert_eq!(backends.close_viewer("s1"), 1, "the final viewer");
    assert_eq!(driver.stops(), vec![("driver".to_owned(), profile.to_owned())]);
    assert_eq!(backends.close_viewer("s1"), 0, "nothing left to close");
    assert_eq!(backends.reopen_viewer("s1"), 0);
}

#[test]
fn a_viewer_holding_the_screen_keeps_the_sweep_away() {
    let (clock, backends) = at(1000.0);
    let driver = Fake::new("driver");
    backends.install("s1", screen(), Path::new("/profiles/alpha"), 60.0, driver.clone());
    assert_eq!(backends.reopen_viewer("s1"), 1);
    set(&clock, 100_000.0);
    assert!(backends.sweep().is_empty(), "an attached viewer is use");
    assert!(!driver.stopped());
    assert_eq!(backends.close_viewer("s1"), 1);
    assert!(driver.stopped(), "closing the final viewer retires the driver");
}

#[test]
fn a_user_controlled_device_stays_connected_even_when_its_session_name_resembles_a_bot_session() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let local = Fake::new("local");
    let remote = Fake::new("remote");
    // Both names carry punctuation the old session-id heuristic read as a route: `case#12` looks
    // like a device key and `me@example.org` like a profile scope.
    backends.install("case#12", Route::Device("desk".to_owned()), profile, 60.0, remote.clone());
    backends.install("case#12", screen(), profile, 60.0, local.clone());
    set(&clock, 5000.0);
    let released = backends.sweep();
    assert_eq!(released, vec!["case#12@/profiles/alpha".to_owned()]);
    assert!(local.stopped());
    assert!(!remote.stopped(), "the user's device is never idle-retired");
    assert_eq!(backends.close_viewer("case#12"), 1, "the device route is still the session's");
    assert!(!remote.stopped(), "closing a viewer never disconnects the user's device");
    assert_eq!(backends.sweep(), Vec::<String>::new());
}

#[test]
fn one_shared_driver_stops_only_when_the_last_session_releases_it() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let shared = Fake::new("shared");
    backends.install("s1", screen(), profile, 60.0, shared.clone());
    backends.install("s2", screen(), profile, 60.0, shared.clone());
    set(&clock, 5000.0);
    let released = backends.sweep();
    assert_eq!(released, vec!["s1@/profiles/alpha".to_owned(), "s2@/profiles/alpha".to_owned()]);
    assert_eq!(shared.stops().len(), 1, "one driver, one stop, once both sessions released it");
    assert_eq!(shared.stops(), vec![("shared".to_owned(), profile.to_owned())]);
}

#[test]
fn separate_drivers_stop_separately() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let first = Fake::new("first");
    let second = Fake::new("second");
    backends.install("s1", screen(), profile, 60.0, first.clone());
    backends.install("s2", screen(), profile, 60.0, second.clone());
    set(&clock, 1060.0);
    assert_eq!(backends.sweep().len(), 2);
    assert!(first.stopped() && second.stopped());
}

#[test]
fn a_call_on_a_session_without_a_driver_is_refused() {
    let (_clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    assert!(backends.call("missing", &screen(), profile).is_none());
    backends.install("s1", screen(), profile, 60.0, Fake::new("driver"));
    assert!(backends.call("s1", &Route::Device("desk".to_owned()), profile).is_none(), "route is part of the key");
    assert!(backends.call("s1", &screen(), Path::new("/profiles/beta")).is_none(), "profile is part of the key");
}

#[test]
fn a_call_settling_inside_the_window_keeps_the_driver() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    set(&clock, 1030.0);
    backends.call("s1", &screen(), profile).expect("live session");
    assert!(!driver.stopped(), "a settled call inside the window keeps the driver");
}

#[test]
fn a_call_settling_after_the_window_retires_the_driver_once() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    let call = backends.call("s1", &screen(), profile).expect("live session");
    set(&clock, 5000.0);
    drop(call);
    assert_eq!(driver.stops().len(), 1, "the settled call is due and retires under its profile");
    assert_eq!(driver.stops(), vec![("driver".to_owned(), profile.to_owned())]);
    assert!(backends.sweep().is_empty());
}

#[test]
fn dropping_a_call_after_shutdown_stops_nothing_twice() {
    let (_clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    let call = backends.call("s1", &screen(), profile).expect("live session");
    backends.shutdown();
    drop(call);
    assert_eq!(driver.stops().len(), 1);
    assert!(backends.sweep().is_empty());
}

#[test]
fn shutdown_stops_every_driver_under_its_profile() {
    let (_clock, backends) = at(1000.0);
    let first = Fake::new("first");
    let second = Fake::new("second");
    backends.install("s1", screen(), Path::new("/profiles/alpha"), 60.0, first.clone());
    backends.install("s2", Route::Device("desk".to_owned()), Path::new("/profiles/beta"), 60.0, second.clone());
    backends.shutdown();
    assert_eq!(first.stops(), vec![("first".to_owned(), PathBuf::from("/profiles/alpha"))]);
    assert_eq!(second.stops(), vec![("second".to_owned(), PathBuf::from("/profiles/beta"))]);
    assert!(backends.sweep().is_empty());
    assert_eq!(backends.reopen_viewer("s1"), 0);
}

#[test]
fn a_reopened_viewer_resets_the_window_for_every_route_of_the_session() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let local = Fake::new("local");
    let remote = Fake::new("remote");
    backends.install("s1", screen(), profile, 60.0, local.clone());
    backends.install("s1", Route::Device("desk".to_owned()), profile, 60.0, remote.clone());
    backends.install("other", screen(), profile, 60.0, Fake::new("other"));
    set(&clock, 5000.0);
    assert_eq!(backends.reopen_viewer("s1"), 2, "only s1's routes");
    assert!(backends.reopen_viewer("missing") == 0);
    assert_eq!(backends.sweep(), vec!["other@/profiles/alpha".to_owned()]);
    assert!(!local.stopped(), "the reopened viewer reset the window");
    assert!(!remote.stopped());
}

#[test]
fn a_second_screen_call_shares_the_session_and_only_the_last_settle_retires() {
    let (clock, backends) = at(1000.0);
    let profile = Path::new("/profiles/alpha");
    let driver = Fake::new("driver");
    backends.install("s1", screen(), profile, 60.0, driver.clone());
    let first = backends.call("s1", &screen(), profile).expect("live session");
    let second = backends.call("s1", &screen(), profile).expect("live session");
    set(&clock, 5000.0);
    assert!(backends.sweep().is_empty());
    drop(first);
    assert!(!driver.stopped(), "the second call still holds the session");
    drop(second);
    assert_eq!(driver.stops().len(), 1, "the last settle retires it");
}

#[test]
fn the_system_clock_registry_releases_a_due_screen() {
    let backends = Backends::new();
    let driver = Fake::new("driver");
    #[cfg(unix)]
    let profile = Path::new("/profiles/alpha");
    #[cfg(windows)]
    let profile = Path::new("C:\\profiles\\alpha");
    backends.install("s1", screen(), profile, 1.0, driver.clone());
    // A one-second window with a real clock: not due immediately, due once a second has passed.
    assert!(backends.sweep().is_empty());
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(backends.sweep().len(), 1);
    assert!(driver.stopped());
}

#[test]
fn a_screen_named_like_a_device_still_follows_the_screen_window() {
    let (clock, backends) = at(1000.0);
    let driver = Fake::new("driver");
    // Punctuation alone never chooses the route: this is a screen session that happens to carry a
    // `#` and a device-looking task name, and it still expires with the screen's window.
    backends.install("desk#7@home", screen(), Path::new("/profiles/alpha"), 60.0, driver.clone());
    set(&clock, 1060.0);
    assert_eq!(backends.sweep(), vec!["desk#7@home@/profiles/alpha".to_owned()]);
    assert!(driver.stopped());
}

#[test]
fn a_device_key_carries_its_task_and_a_screen_key_is_the_session_alone() {
    let device = Route::Device("desk".to_owned());
    assert_eq!(device.scoped("s1"), "s1#desk");
    assert!(device.device());
    let screen = Route::Screen;
    assert_eq!(screen.scoped("s1"), "s1");
    assert!(!screen.device());
}
