//! The Unix socket path handed to Herdr Core, which must fit a `sockaddr_un`.

use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

/// Core opens a holder socket beside the session socket with a dot and 8 hex digits.
const HOLDER_ID: usize = 8;

/// Core's own pick: the runtime directory when there is one, else beside the state.
fn default_socket(home: &Path, runtime: Option<&Path>, session: &str) -> PathBuf {
    let base = match runtime {
        Some(dir) => dir.join("herdr-core"),
        None => home.join("state").join("herdr-core").join(session),
    };
    base.join(format!("{session}.sock"))
}

/// Whether Core accepts a session socket at `socket`: Core also opens a holder socket
/// beside it (`<stem>.holder.sock`), whose per-holder names are the longest path.
pub(super) fn fits(socket: &Path, limit: usize) -> bool {
    let holder = socket.with_extension("holder.sock");
    let longest = holder.as_os_str().len() + 1 + HOLDER_ID;
    socket.as_os_str().len().max(longest) <= limit
}

/// The runtime directory Core picks: `XDG_RUNTIME_DIR` when set and non-empty,
/// else `/run/user/<uid>` when that directory exists.
pub(super) fn runtime_dir(xdg: Option<OsString>, run_user: &Path) -> Option<PathBuf> {
    xdg.filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| run_user.is_dir().then(|| run_user.to_owned()))
}

/// Core reads `socket` from its own config when `HC_SOCKET` is unset. A profile that
/// already configures one keeps it: Mercury must not override a working choice.
pub(super) fn config_pins_socket(config: &Path) -> bool {
    fs::read_to_string(config).is_ok_and(|text| {
        text.lines().any(|line| {
            line.split_once('=')
                .is_some_and(|(key, value)| key.trim() == "socket" && !value.trim().is_empty())
        })
    })
}

/// `HC_SOCKET` to hand Core when its own pick is longer than `limit`, else `None`.
/// The fallback sits directly under `/tmp`, short enough for the macOS 103-byte
/// limit, and is named after the profile's unguessable session.
pub(super) fn socket_env(
    home: &Path,
    session: &str,
    runtime: Option<&Path>,
    limit: usize,
) -> Option<PathBuf> {
    let default = default_socket(home, runtime, session);
    let config = home.join("config").join("herdr-core").join("config.toml");
    if fits(&default, limit) || config_pins_socket(&config) {
        return None;
    }
    Some(
        PathBuf::from("/tmp")
            .join(format!("mercury-{session}"))
            .join(format!("{session}.sock")),
    )
}

#[cfg(unix)]
pub(super) fn run_user_dir(uid: u32) -> PathBuf {
    PathBuf::from(format!("/run/user/{uid}"))
}

#[cfg(unix)]
pub(super) fn socket_limit() -> usize {
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_path.len() - 1
}
