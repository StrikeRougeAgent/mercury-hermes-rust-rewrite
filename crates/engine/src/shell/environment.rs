//! Environment inherited by a local composer command.
use std::{
    collections::{BTreeMap, HashSet},
    env,
    ffi::OsString,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::LazyLock,
};

pub(super) use crate::privacy::redact_capture as redact;

const MANAGED_PREFIXES: &[&str] = &[
    "HERMES_",
    "_HERMES_",
    "TERMINAL_",
    "AUXILIARY_",
    "API_SERVER_",
    "WEBHOOK_",
    "GEMINI_",
    "GOOGLE_GENAI_",
    "AI_GATEWAY_",
    "MCP_",
    "PLUGIN_",
    "GATEWAY_",
    "OPENAI_",
    "OPENROUTER_",
    "ANTHROPIC_",
    "AZURE_OPENAI_",
    "VERTEX_",
    "OLLAMA_",
    "TELEGRAM_",
    "DISCORD_",
    "SLACK_",
    "WHATSAPP_",
    "SIGNAL_",
    "MATRIX_",
    "BUZZ_",
    "EMAIL_",
    "FEISHU_",
    "LARK_",
    "WEIXIN_",
    "WECHAT_",
    "DINGTALK_",
    "MSGRAPH_",
    "MATTERMOST_",
    "QQ_",
    "AGENTMAIL_",
    "TWILIO_",
    "VERCEL_",
    "MODAL_",
    "DAYTONA_",
    "LD_",
    "DYLD_",
    "BASH_FUNC_",
];

const MANAGED_NAMES: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITHUB_APP_ID",
    "GITHUB_APP_INSTALLATION_ID",
    "GITHUB_APP_PRIVATE_KEY_PATH",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AWS_BEARER_TOKEN_BEDROCK",
    "LLM_MODEL",
    "FIRECRAWL_API_URL",
    "BASH_ENV",
    "BASHOPTS",
    "CDPATH",
    "ENV",
    "NODE_OPTIONS",
    "PERL5OPT",
    "PROMPT_COMMAND",
    "PS4",
    "PYTHONHOME",
    "PYTHONSTARTUP",
    "RUBYOPT",
    "SHELLOPTS",
    "ZDOTDIR",
    "CONDA_PREFIX",
    "VIRTUAL_ENV",
    "PWD",
    "OLDPWD",
];

const CREDENTIAL_SUFFIXES: &[&str] = &[
    "_API_KEY",
    "_APIKEY",
    "_ACCESS_KEY",
    "_ACCESS_KEY_ID",
    "_AUTH",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PASSWD",
    "_PRIVATE_KEY",
    "_CREDENTIAL",
    "_CREDENTIALS",
];

pub(super) struct Environment {
    pub(super) values: Vec<(OsString, OsString)>,
    pub(super) programs: Vec<String>,
}

pub(super) fn snapshot(cwd: &Path, _shell: &Path, script: &str) -> Environment {
    static LAUNCH_KEYS: LazyLock<HashSet<String>> = LazyLock::new(launch_keys);
    let mut values = Vec::new();
    let mut path = Vec::new();
    #[cfg(unix)]
    path.extend([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
    #[cfg(windows)]
    if let Some(system) = _shell.parent() {
        path.push(system.to_owned());
    }
    for (key, value) in env::vars_os() {
        let name = key.to_string_lossy();
        if excluded(&name, &LAUNCH_KEYS) {
            continue;
        }
        if name.eq_ignore_ascii_case("PATH") {
            for dir in env::split_paths(&value) {
                if dir.is_absolute() && !dir.starts_with(cwd) && !path.contains(&dir) {
                    path.push(dir);
                }
            }
            continue;
        }
        if cfg!(windows)
            && ["COMSPEC", "PATHEXT", "NoDefaultCurrentDirectoryInExePath"]
                .iter()
                .any(|reserved| name.eq_ignore_ascii_case(reserved))
        {
            continue;
        }
        values.push((key, value));
    }
    if let Ok(joined) = env::join_paths(&path) {
        values.push(("PATH".into(), joined));
    }
    #[cfg(windows)]
    {
        values.push(("COMSPEC".into(), _shell.as_os_str().to_owned()));
        values.push(("PATHEXT".into(), ".EXE".into()));
        values.push(("NoDefaultCurrentDirectoryInExePath".into(), "1".into()));
    }
    let mut programs = Vec::new();
    // Inspect only names present in this command. Keep both the bare spelling and
    // matching absolute paths so an explicitly chosen interpreter can be used.
    let spelling = script.to_ascii_lowercase();
    let mut seen = HashSet::new();
    for word in
        spelling.split(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.')))
    {
        let name = word.strip_suffix(".exe").unwrap_or(word);
        let numbered_python = name
            .strip_prefix("python3.")
            .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()));
        // These names also occur in third-party tool directories. Admit them
        // only when the native shell's system directory supplies their executable.
        let windows_system_utility = cfg!(windows) && matches!(name, "find" | "fc" | "timeout");
        if !(numbered_python
            || windows_system_utility
            || matches!(name, "python" | "python3" | "findstr" | "rg" | "git"))
            || !seen.insert(name)
        {
            continue;
        }
        let filename = format!("{name}{}", env::consts::EXE_SUFFIX);
        let paths = path
            .iter()
            .filter(|dir| !windows_system_utility || Some(dir.as_path()) == _shell.parent())
            .map(|dir| dir.join(&filename))
            .filter(|file| file.is_file());
        let mut found = false;
        for executable in paths {
            if let Some(absolute) = executable.to_str() {
                programs.push(absolute.to_owned());
                found = true;
            }
        }
        if found {
            programs.push(name.to_owned());
            if filename != name {
                programs.push(filename);
            }
        }
    }
    Environment { values, programs }
}

fn excluded(name: &str, launch_keys: &HashSet<String>) -> bool {
    let name = name.to_ascii_uppercase();
    if (launch_keys.contains(&name) && !is_operator_global(&name))
        || MANAGED_NAMES.contains(&name.as_str())
        || (cfg!(windows) && (name == "CD" || name.starts_with('=')))
    {
        return true;
    }

    // Stock permits the user's AWS operator tools and first-party Claude CLI login.
    if name.starts_with("AWS_")
        || matches!(
            name.as_str(),
            "CLAUDE_CODE_OAUTH_TOKEN" | "SLACK_USER_TOKEN"
        )
    {
        return false;
    }

    MANAGED_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
        || CREDENTIAL_SUFFIXES
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || matches!(
            name.as_str(),
            "API_KEY" | "APIKEY" | "TOKEN" | "SECRET" | "PASSWORD" | "PASSWD" | "CREDENTIAL"
        )
}

fn is_operator_global(name: &str) -> bool {
    name.starts_with("LC_")
        || matches!(
            name,
            "PATH"
                | "HOME"
                | "USER"
                | "USERPROFILE"
                | "SYSTEMROOT"
                | "WINDIR"
                | "COMSPEC"
                | "PATHEXT"
                | "LANG"
                | "TZ"
                | "SHELL"
                | "TMP"
                | "TEMP"
                | "TMPDIR"
                | "PYTHONPATH"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
        )
}

const DOTENV_BYTES: u64 = 1024 * 1024;

/// The profile `.env` values, parsed with the same rules the CLIProxyAPI
/// configuration loader has always used. A missing, non-file, or oversized
/// `.env` yields no values.
pub fn dotenv_values(home: &Path) -> BTreeMap<String, String> {
    let path = home.join(".env");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= DOTENV_BYTES => {}
        _ => return BTreeMap::new(),
    }
    fs::File::open(path).map(read_dotenv).unwrap_or_default()
}

fn read_dotenv(file: impl Read) -> BTreeMap<String, String> {
    // The file may grow after the metadata check. Never parse a truncated value.
    let mut text = String::new();
    match file.take(DOTENV_BYTES + 1).read_to_string(&mut text) {
        Ok(bytes) if bytes as u64 <= DOTENV_BYTES => dotenv_parse(&text),
        _ => BTreeMap::new(),
    }
}

fn dotenv_variable(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 128
        && bytes
            .next()
            .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

fn dotenv_parse(text: &str) -> BTreeMap<String, String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").map_or(line, str::trim_start);
            let (name, raw) = line.split_once('=')?;
            let name = name.trim();
            if !dotenv_variable(name) {
                return None;
            }
            let raw = raw.trim();
            let value = match raw.as_bytes().first() {
                Some(b'\'' | b'"') => {
                    let quote = raw.chars().next()?;
                    raw[1..].split_once(quote)?.0
                }
                _ => raw
                    .split_once(" #")
                    .map_or(raw, |(value, _)| value.trim_end()),
            };
            Some((name.to_owned(), value.to_owned()))
        })
        .collect()
}

fn launch_keys() -> HashSet<String> {
    // Native profiles do not hydrate dotenv into the owner. A stock launcher can
    // still supply its profile's exported values before starting the native owner.
    let stock_home = env::var_os("HERMES_HOME")
        .map(PathBuf::from)
        .or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().join(".hermes")));
    [stock_home, crate::Session::default_dir().ok()]
        .into_iter()
        .flatten()
        .flat_map(|home| {
            let mut keys: Vec<_> = fs::read_to_string(home.join(".env")).ok()
                .into_iter().flat_map(|text| dotenv_keys(&text).collect::<Vec<_>>()).collect();
            keys.extend(crate::models::cliproxyapi_credential_variables(&home).into_iter().map(|name| name.to_ascii_uppercase()));
            keys
        })
        .collect()
}

fn dotenv_keys(text: &str) -> impl Iterator<Item = String> + '_ {
    text.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let line = line
                .strip_prefix("export")
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map_or(line, str::trim_start);
            let (name, _) = line.split_once('=')?;
            let name = name.trim_end().trim_matches('\'');
            (!name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
            .then(|| name.to_ascii_uppercase())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_loads_a_complete_mebibyte_and_refuses_larger_or_invalid_files() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join(".env");
        let load = || dotenv_values(home.path());
        assert!(load().is_empty());
        let mut content = format!("#{}\nOK=1", " ".repeat(1_048_576 - 6));
        fs::write(&file, &content).unwrap();
        assert_eq!(load(), BTreeMap::from([("OK".to_owned(), "1".to_owned())]));
        content.push('2');
        assert!(read_dotenv(content.as_bytes()).is_empty());
        fs::write(&file, content).unwrap();
        assert!(load().is_empty());
        fs::write(&file, "OK=short").unwrap();
        assert_eq!(load().get("OK").unwrap(), "short");
        fs::write(&file, b"OK=1\nBAD=\xff").unwrap();
        assert!(load().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn dotenv_does_not_follow_a_profile_symlink() {
        let home = tempfile::tempdir().unwrap();
        let other = home.path().join("other");
        fs::write(&other, "OK=1").unwrap();
        std::os::unix::fs::symlink(other, home.path().join(".env")).unwrap();
        assert!(dotenv_values(home.path()).is_empty());
    }

    #[test]
    fn parses_dotenv_values_with_the_profile_loader_rules() {
        let values = dotenv_parse(
            "\u{feff}export FOO=one # note\nBAR='two'\nEMPTY=\nQUOTED=\"a b\"\n\"BAD\"=x\n1NOPE=x\nNO_EQUALS\n",
        );
        assert_eq!(values.get("FOO").map(String::as_str), Some("one"));
        assert_eq!(values.get("BAR").map(String::as_str), Some("two"));
        assert_eq!(values.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(values.get("QUOTED").map(String::as_str), Some("a b"));
        assert!(!values.contains_key("BAD"));
        assert!(!values.contains_key("1NOPE"));
        assert_eq!(values.len(), 4);
        assert!(dotenv_variable(&format!("_{}", "x".repeat(127))));
        assert!(!dotenv_variable(&"x".repeat(129)));
        assert!(!dotenv_variable("A-1"));
        assert_eq!(dotenv_parse("A=x#y\nB=one # comment\nC='open"), BTreeMap::from([
            ("A".into(), "x#y".into()), ("B".into(), "one".into()),
        ]));
    }

    #[test]
    fn drops_launch_credentials_and_startup_hooks_while_retaining_operator_environment() {
        let launch = dotenv_keys(
            "\u{feff}export launch_flag = test\n'CUSTOM_SETTING'=x\npath=global\n# NOTE=y",
        )
        .collect();
        for name in [
            "launch_flag",
            "CUSTOM_SETTING",
            "openai_api_key",
            "HERMES_RUST_GATEWAY_TOKEN",
            "terminal_env",
            "MCP_EXAMPLE_ENDPOINT",
            "PLUGIN_ENDPOINT",
            "PRIVATE_SERVICE_SECRET",
            "GITHUB_TOKEN",
            "DISCORD_ALLOWED_USERS",
            "AUXILIARY_UTILITY_BASE_URL",
            "AWS_BEARER_TOKEN_BEDROCK",
            "BASH_ENV",
            "BASH_FUNC_builtin%%",
            "LD_PRELOAD",
            "PWD",
        ] {
            assert!(excluded(name, &launch), "{name}");
        }
        for name in [
            "Path",
            "HOME",
            "LANG",
            "TMP",
            "TERM",
            "PYTHONPATH",
            "SSH_AUTH_SOCK",
            "AWS_ACCESS_KEY_ID",
            "AWS_SESSION_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "SLACK_USER_TOKEN",
            "USER_SETTING",
            "DEMO_ALLOWED_SENDER",
        ] {
            assert!(!excluded(name, &launch), "{name}");
        }
    }
}
