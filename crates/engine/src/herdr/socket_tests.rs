use super::socket;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

const SESSION: &str = "hm-0123456789abcdef01234567";

fn short_socket() -> PathBuf {
    PathBuf::from("/tmp")
        .join(format!("mercury-{SESSION}"))
        .join(format!("{SESSION}.sock"))
}

#[test]
fn the_holder_socket_decides_whether_a_session_socket_fits() {
    let stem = |bytes: usize| PathBuf::from("/tmp").join(format!("{}.sock", "s".repeat(bytes)));
    assert!(socket::fits(&stem(10), 103), "a short socket fits");
    assert!(socket::fits(&stem(77), 103), "a holder ending at the limit fits");
    assert!(!socket::fits(&stem(78), 103), "one byte past the limit does not fit");
    let long_extension = PathBuf::from("/tmp").join(format!("x.{}", "e".repeat(120)));
    assert!(!socket::fits(&long_extension, 103), "the session socket can be the longer path");
}

#[test]
fn the_runtime_directory_prefers_a_non_empty_xdg_runtime_dir() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("absent");
    assert_eq!(
        socket::runtime_dir(Some(OsString::from("/run/user/1000")), &missing),
        Some(PathBuf::from("/run/user/1000"))
    );
    assert_eq!(
        socket::runtime_dir(Some(OsString::new()), root.path()),
        Some(root.path().to_owned())
    );
    assert_eq!(socket::runtime_dir(None, root.path()), Some(root.path().to_owned()));
    assert_eq!(socket::runtime_dir(Some(OsString::new()), &missing), None);
    assert_eq!(socket::runtime_dir(None, &missing), None);
}

#[test]
fn a_profile_socket_configuration_is_respected() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    assert!(!socket::config_pins_socket(&config), "a missing config pins nothing");
    fs::create_dir(&config).unwrap();
    assert!(!socket::config_pins_socket(&config), "an unreadable config pins nothing");
    fs::remove_dir(&config).unwrap();
    for (text, pinned) in [
        ("socket = \"/tmp/short/core.sock\"\n", true),
        ("  socket=\"/tmp/short/core.sock\"\n", true),
        ("shell = [\"bash\"]\nsocket = \"/tmp/core.sock\"\n", true),
        ("# socket = \"/tmp/core.sock\"\n", false),
        ("socket =\n", false),
        ("socket_path = \"/tmp/core.sock\"\n", false),
        ("shell = [\"socket\"]\n", false),
    ] {
        fs::write(&config, text).unwrap();
        assert_eq!(socket::config_pins_socket(&config), pinned, "{text:?}");
    }
}

#[test]
fn a_short_runtime_socket_is_left_to_core() {
    let home = PathBuf::from("/profiles/alpha/terminal-host");
    assert_eq!(
        socket::socket_env(&home, SESSION, Some(Path::new("/run/user/1000")), 74),
        None
    );
    assert_eq!(
        socket::socket_env(&home, SESSION, Some(Path::new("/run/user/1000")), 73),
        Some(short_socket())
    );
    assert_eq!(socket::socket_env(&home, SESSION, None, 103), Some(short_socket()));
    assert!(socket::fits(&short_socket(), 103), "the fallback fits the macOS limit");
}

#[test]
fn a_sixteen_byte_profile_cannot_fit_core_socket() {
    // The state socket adds 108 bytes to the profile root: 14 for terminal-host,
    // 18 for state/herdr-core/<session>, 33 for <session>.sock, and 15 for the
    // holder socket plus its 8-digit id. macOS allows 103 bytes.
    let profile = Path::new("/aaaaaaaaaaaaaaa");
    let socket = profile
        .join("terminal-host/state/herdr-core")
        .join(SESSION)
        .join(format!("{SESSION}.sock"));
    assert_eq!(socket.as_os_str().len(), 16 + 92);
    assert!(!socket::fits(&socket, 103), "macOS cannot fit a 16-byte profile");
}

#[test]
fn a_configured_profile_socket_is_not_overridden() {
    let profile = tempfile::tempdir().unwrap();
    let home = profile.path().join("terminal-host");
    let config = home.join("config").join("herdr-core").join("config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "socket = \"/tmp/short/core.sock\"\n").unwrap();
    assert_eq!(socket::socket_env(&home, SESSION, None, 103), None);
    fs::remove_file(&config).unwrap();
    assert_eq!(socket::socket_env(&home, SESSION, None, 103), Some(short_socket()));
}

#[cfg(unix)]
use super::{host_runtime, socket_for_runtime, socket_override};

#[cfg(unix)]
#[test]
fn the_user_runtime_directory_and_limit_match_the_platform() {
    assert_eq!(socket::run_user_dir(1000), PathBuf::from("/run/user/1000"));
    let expected = if cfg!(target_os = "macos") { 103 } else { 107 };
    assert_eq!(socket::socket_limit(), expected);
}

#[cfg(unix)]
#[test]
fn a_long_profile_path_gets_a_short_core_socket() {
    let profile = tempfile::tempdir().unwrap();
    let home = profile.path().join("terminal-host");
    fs::create_dir_all(&home).unwrap();
    assert_eq!(socket_for_runtime(&home, SESSION, None), Some(short_socket()));
    assert!(socket::fits(&short_socket(), socket::socket_limit()));
    assert_eq!(
        socket_for_runtime(&home, SESSION, Some(Path::new("/run/user/1000"))),
        None
    );
}

#[cfg(unix)]
#[test]
fn the_host_socket_override_follows_the_runtime_environment() {
    let profile = tempfile::tempdir().unwrap();
    let home = profile.path().join("terminal-host");
    fs::create_dir_all(&home).unwrap();
    match socket_override(&home, SESSION) {
        Some(path) => assert_eq!(path, short_socket()),
        None => assert!(
            host_runtime().is_some(),
            "a long profile without a runtime directory must get a short socket"
        ),
    }
}
