//! A terminal record outlives the gateway that wrote it, so a retry after an upgrade must recognise the
//! command that an earlier version recorded.
use super::*;
use crate::processes::{Registry, Request};

const COMMAND: &str = "printf ran";
/// SHA-256 of `["/bin/bash","--noprofile","--norc","-c","printf ran"]`, as versions without the OOM
/// prefix recorded it. It is a literal, so the code under test cannot change what the test expects.
const RECORDED_DIGEST: &str = "6cf7786a0bcee0dc1387af52f9b91bdf0cf32d489dc2d25d1c834dd3a92c910e";

/// Answers as Core does for a command that has finished, and keeps every request it gets.
const CORE: &str = r#"while IFS= read -r query; do
    printf '%s\n' "$query" >> requests
    case "$query" in
        *'"method":"hello"'*) result='{"generation":1,"version":"0.1.22"}' ;;
        *'"method":"terminal.list"'*) result='{"terminals":[]}' ;;
        *'"method":"terminal.run"'*) result='{}' ;;
        *'"method":"terminal.get"'*) result='{"state":"finished","pid":42,"exit_code":0}' ;;
        *'"method":"terminal.read"'*) result='{"text":"ran"}' ;;
        *) exit 1 ;;
    esac
    printf '{"id":1,"result":%s}\n' "$result"
done
"#;

struct Fixture {
    folder: tempfile::TempDir,
    core: Core,
}

impl Fixture {
    fn new() -> Result<Self> {
        let folder = tempfile::tempdir()?;
        let mut core = Core::new(folder.path())?;
        // Core starts as `<binary> connect` in this folder, so the shell runs the file `connect`.
        core.binary = "/bin/sh".into();
        fs::write(core.profile.join("terminal-host/connect"), CORE)?;
        fs::create_dir(core.profile.join("other"))?;
        Ok(Self { folder, core })
    }

    fn id(&self) -> Result<String> {
        self.core.agent_launch_id("chat", "7:call")
    }

    fn record(&self) -> Result<String> {
        Ok(fs::read_to_string(self.core.record_path(&self.id()?)?)?)
    }

    /// Writes the record that a version without the OOM prefix left for `COMMAND`.
    fn write_old_record(&self) -> Result<()> {
        let id = self.id()?;
        let record = json!({
            "id": id,
            "cwd": self.core.profile,
            "shell": "bash",
            "conversation_id": "chat",
            "tool_call_id": "7:call",
            "release_turn": 7,
            "name": hex(&hash(id.as_bytes())[..16]),
            "closed": false,
            "argv_digest": RECORDED_DIGEST,
        });
        Ok(fs::write(self.core.record_path(&id)?, record.to_string())?)
    }

    /// Sends the same tool call through a new registry, as a restarted gateway does.
    async fn call(&self, command: &str, cwd: &Path) -> Result<Value> {
        let mut registry = Registry::new(self.folder.path(), self.folder.path())
            .with_terminals(Some((self.core.clone(), "chat".into())));
        let arguments = json!({"command":command,"workdir":cwd,"pty":true,"background":true});
        registry
            .invoke(Request::parse("terminal", arguments)?, 7, "call", None)
            .await
    }

    fn requests(&self, method: &str) -> Result<Vec<Value>> {
        let text = fs::read_to_string(self.core.profile.join("terminal-host/requests"))?;
        let all: Vec<Value> = text
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        Ok(all
            .into_iter()
            .filter(|request| request["method"] == method)
            .collect())
    }
}

#[tokio::test]
async fn a_retry_recovers_the_terminal_that_an_earlier_version_recorded() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.write_old_record()?;
    let before = fixture.record()?;

    let replay = fixture.call(COMMAND, &fixture.core.profile).await?;
    assert_eq!(replay["terminal_id"], fixture.id()?, "{replay}");
    assert_eq!(replay["output"], "ran", "{replay}");
    assert!(!fixture.requests("terminal.get")?.is_empty());

    let other = fixture.core.profile.join("other");
    for (command, cwd) in [("printf changed", &fixture.core.profile), (COMMAND, &other)] {
        let error = fixture
            .call(command, cwd)
            .await
            .err()
            .context("A changed launch was accepted")?;
        assert_eq!(error.to_string(), "Conflicting terminal launch");
    }
    assert!(fixture.requests("terminal.run")?.is_empty(), "the command ran again");
    assert_eq!(fixture.record()?, before);
    Ok(())
}

#[tokio::test]
async fn a_new_launch_records_the_command_without_the_oom_prefix_and_runs_once() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.call(COMMAND, &fixture.core.profile).await?;
    let record: Value = serde_json::from_str(&fixture.record()?)?;
    assert_eq!(record["argv_digest"], RECORDED_DIGEST);
    assert_eq!(record["shell"], "bash");

    fixture.call(COMMAND, &fixture.core.profile).await?;
    let runs = fixture.requests("terminal.run")?;
    assert_eq!(runs.len(), 1, "{runs:?}");
    let argv: Vec<String> = serde_json::from_value(runs[0]["params"]["argv"].clone())?;
    let command = ["/bin/bash", "--noprofile", "--norc", "-c", COMMAND];
    let prefix = argv
        .strip_suffix(&command.map(str::to_owned))
        .context("The command changed")?;
    let raises_score = prefix.iter().any(|part| part.contains("oom_score_adj"));
    assert_eq!(raises_score, cfg!(target_os = "linux"), "{argv:?}");
    Ok(())
}

#[tokio::test]
async fn a_user_shell_starts_without_the_oom_prefix() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture
        .core
        .launch_shell(&fixture.core.profile, 80, 24, None)
        .await?;
    let runs = fixture.requests("terminal.run")?;
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["params"]["argv"].as_array().map(Vec::len), Some(1), "{runs:?}");
    Ok(())
}

#[tokio::test]
async fn a_core_refusal_reaches_its_caller_through_the_connection_error() -> Result<()> {
    let profile = tempfile::tempdir()?;
    let mut core = Core::new(profile.path())?;
    core.binary = "/bin/sh".into();
    fs::write(
        core.profile.join("terminal-host/connect"),
        "#!/bin/sh\nprintf '%s\\n' 'the socket path for session \"hm-x\" is too long here (180 bytes; this system allows 103)' >&2\nexit 2\n",
    )?;
    let error = wire::Connection::open(&core, false)
        .await
        .err()
        .context("Core refusal was lost")?;
    let text = format!("{error:#}");
    assert!(
        text.contains("the socket path for session \"hm-x\" is too long here"),
        "{text}"
    );
    assert!(text.contains("Herdr Core reported:"), "{text}");
    Ok(())
}

#[tokio::test]
async fn a_long_profile_hands_the_core_command_a_short_hc_socket() -> Result<()> {
    let folder = tempfile::tempdir()?;
    let core = Core::new(folder.path())?;
    let command = core.command()?;
    let socket = command
        .as_std()
        .get_envs()
        .find(|(key, _)| *key == std::ffi::OsStr::new("HC_SOCKET"))
        .and_then(|(_, value)| value)
        .map(PathBuf::from);
    let runtime = socket::runtime_dir(
        std::env::var_os("XDG_RUNTIME_DIR"),
        &socket::run_user_dir(unsafe { libc::getuid() }),
    );
    match socket {
        Some(path) => {
            assert!(socket::fits(&path, socket::socket_limit()), "{path:?}");
            let session = &core.session;
            assert_eq!(path, PathBuf::from(format!("/tmp/mercury-{session}/{session}.sock")));
        }
        None => assert!(
            runtime.is_some() || socket::run_user_dir(unsafe { libc::getuid() }).is_dir(),
            "a long profile without a runtime directory must get HC_SOCKET"
        ),
    }
    Ok(())
}
