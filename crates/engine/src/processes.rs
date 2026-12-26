//! Pipe-backed commands owned by a single gateway session. Only the gateway
//! grants a session this registry. Dropping it stops pipe jobs and detaches PTY readers.
use crate::{checkpoint, settings::ProfileSettings, tools};
use anyhow::{Context, Result, bail, ensure};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
mod controls;
#[cfg(unix)]
#[path = "processes/group_unix.rs"]
mod group;
#[cfg(windows)]
#[path = "processes/group.windows.rs"]
mod group;
pub use controls::{ProcessCompletion, ProcessControls};
mod oom;
pub(crate) use oom::first_to_end;
#[cfg(test)]
mod completion_tests;
#[cfg(test)]
pub(crate) mod oom_tests;
mod pty;
mod receipt;
use pty::Input;
use receipt::Receipt;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

const MAX_OUTPUT: usize = 98_304;
const MAX_JOBS: usize = 64;
const MAX_SECONDS: u64 = 3_600;

pub(crate) fn specs(checkpoints_enabled: bool) -> [Value; 2] {
    let spec = |name, description, properties, required| {
        json!({
            "type": "function", "function": {"name": name, "description": description,
            "parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}
        })
    };
    let mut terminal_properties = json!({
        "command":{"type":"string"},
        "background":{"type":"boolean","default":false},
        "timeout":{"type":"integer","minimum":1,"maximum":MAX_SECONDS},
        "workdir":{"type":"string"},
        "pty":{"type":"boolean","default":false},
        "persist_on_release":{"type":"boolean","default":false,"description":"Keep a background job when its agent turn is abandoned; pipe jobs do not survive gateway exit."}
    });
    if checkpoints_enabled {
        terminal_properties["checkpoint_paths"] = json!({
            "type":"array","items":{"type":"string"},"minItems":0,"maxItems":32,
            "description":"Omit or pass [] when no files need rollback. Otherwise list the specific workspace-relative UTF-8 files this foreground command will modify. Directories and empty strings are invalid."
        });
    }
    [
        spec(
            "terminal",
            "Run a local Bash command. Foreground commands return their output, exit code and working directory. Background commands return a process session_id for process_manage.",
            terminal_properties,
            json!(["command"]),
        ),
        spec(
            "process_manage",
            "Manage a process created by this conversation. Poll consumes new output, log reads the retained output, wait waits for exit, write sends raw text, submit adds a newline, close sends EOF, and kill terminates the managed process group.",
            json!({"action":{"enum":["list","poll","log","wait","write","submit","close","kill"]},
                "session_id":{"type":"string"},"data":{"type":"string"},"timeout":{"type":"integer","minimum":1,"maximum":MAX_SECONDS},
                "offset":{"type":"integer"},"byte_offset":{"type":"integer","minimum":0,"description":"Resume the selected log lines at next_byte_offset."},"limit":{"type":"integer","minimum":1,"maximum":2000}}),
            json!(["action"]),
        ),
    ]
}

pub(crate) fn is_recognized_terminal_spec(spec: &Value) -> bool {
    let [disabled, _] = specs(false);
    let [enabled, _] = specs(true);
    let mut previous = enabled.clone();
    let paths = &mut previous["function"]["parameters"]["properties"]["checkpoint_paths"];
    paths["minItems"] = json!(1);
    paths["description"] = json!("Optional. Omit unless this foreground command will modify specific workspace-relative UTF-8 files for rollback (never pass empty strings or directory paths like '.').");
    let mut legacy = previous.clone();
    legacy["function"]["parameters"]["properties"]["checkpoint_paths"]["description"] =
        json!("With workspace checkpoints enabled, select workspace-relative UTF-8 files for a foreground command's rollback.");
    [disabled, enabled, previous, legacy].contains(spec)
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Launch {
    command: String,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    pty: bool,
    timeout: Option<u64>,
    workdir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkpoint_paths: Option<Vec<PathBuf>>,
    #[serde(default, skip_serializing_if = "is_false")]
    persist_on_release: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    notify_on_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    watch_patterns: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    heartbeat_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_output_chars: Option<usize>,
}
fn is_false(value: &bool) -> bool { !*value }

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    List,
    Poll,
    Log,
    Wait,
    Write,
    Submit,
    Close,
    Kill,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manage {
    action: Action,
    session_id: Option<String>,
    data: Option<String>,
    timeout: Option<u64>,
    offset: Option<i64>,
    byte_offset: Option<usize>,
    limit: Option<usize>,
}

pub(crate) enum Request {
    Launch(Launch),
    Manage(Manage),
}

impl Request {
    pub fn parse(name: &str, args: Value) -> Result<Self> {
        match name {
            "terminal" => {
                let mut a: Launch = serde_json::from_value(args)?;
                a.checkpoint_paths = a.checkpoint_paths.filter(|paths| !paths.is_empty());
                ensure!(
                    !a.command.trim().is_empty()
                        && a.command.len() <= 64 * 1024
                        && !a.command.contains('\0'),
                    "Invalid shell command"
                );
                ensure!(
                    a.timeout.is_none_or(|t| (1..=MAX_SECONDS).contains(&t)),
                    "Invalid timeout"
                );
                ensure!(!a.pty || a.background, "PTY requires background=true");
                ensure!(a.checkpoint_paths.is_none() || !a.background, "Workspace checkpoints require a foreground command");
                ensure!(!a.persist_on_release || a.background, "persist_on_release requires a background job");
                ensure!(
                    !a.persist_on_release || crate::hosted_effects::current_lease().is_none(),
                    "Hosted terminal jobs must stop when their turn ends"
                );
                ensure!(!a.notify_on_complete && !a.notify.unwrap_or(false) && a.watch_patterns.as_ref().is_none_or(Vec::is_empty) && a.heartbeat_seconds.is_none() && a.completion_output_chars.is_none(), "Background process notifications are not supported");
                ensure!(
                    a.workdir.as_ref().is_none_or(|p| p.is_absolute()),
                    "workdir must be absolute"
                );
                Ok(Self::Launch(a))
            }
            "process_manage" => {
                let a: Manage = serde_json::from_value(args)?;
                ensure!(
                    matches!(a.action, Action::List)
                        || a.session_id.as_ref().is_some_and(|id| !id.is_empty()),
                    "session_id is required"
                );
                ensure!(
                    a.data.as_ref().is_none_or(|s| s.len() <= 64 * 1024),
                    "Input too large"
                );
                ensure!(
                    !matches!(a.action, Action::Write | Action::Submit) || a.data.is_some(),
                    "data is required"
                );
                ensure!(
                    a.timeout.is_none_or(|t| (1..=MAX_SECONDS).contains(&t)),
                    "Invalid timeout"
                );
                ensure!(
                    a.limit.is_none_or(|n| (1..=2000).contains(&n)),
                    "Invalid log limit"
                );
                Ok(Self::Manage(a))
            }
            _ => bail!("Unknown process operation"),
        }
    }

    pub fn mutates(&self) -> bool {
        !matches!(
            self,
            Self::Manage(Manage {
                action: Action::List | Action::Log | Action::Poll | Action::Wait,
                ..
            })
        )
    }
}

#[derive(Default)]
struct Log {
    chunks: VecDeque<(bool, Vec<u8>)>,
    tails: [Vec<u8>; 2],
    bytes: usize,
    end: u64,
}

impl Log {
    fn push(&mut self, stderr: bool, bytes: &[u8]) {
        let tail = &mut self.tails[usize::from(stderr)];
        let mut chunk = std::mem::take(tail);
        chunk.extend_from_slice(bytes);
        let complete = chunk.len() - incomplete_tail(&chunk);
        *tail = chunk.split_off(complete);
        if chunk.is_empty() { return; }
        self.append(stderr, chunk);
    }

    fn append(&mut self, stderr: bool, bytes: Vec<u8>) {
        self.end += bytes.len() as u64;
        self.bytes += bytes.len();
        self.chunks.push_back((stderr, bytes));
        while self.bytes > MAX_OUTPUT {
            let (_, removed) = self.chunks.pop_front().unwrap();
            self.bytes -= removed.len();
        }
    }

    /// While the process runs, a character split across reads stays for the
    /// next poll so incremental output never shows a replacement character.
    fn snapshot(&self, from: u64, running: bool) -> (Value, u64) {
        let start = self.end - self.bytes as u64;
        let tails = self.tails.iter().enumerate().filter(|_| !running);
        let end = self.end + tails.clone().map(|(_, bytes)| bytes.len() as u64).sum::<u64>();
        let mut skip = from.saturating_sub(start) as usize;
        let mut remaining = end.saturating_sub(from.max(start)) as usize;
        let (mut combined, mut stdout, mut stderr) = (Vec::new(), Vec::new(), Vec::new());
        let committed = self.chunks.iter().map(|(err, bytes)| (*err, bytes));
        for (is_error, bytes) in committed.chain(tails.map(|(i, bytes)| (i == 1, bytes))) {
            if remaining == 0 {
                break;
            }
            if skip >= bytes.len() {
                skip -= bytes.len();
                continue;
            }
            let data = &bytes[skip..bytes.len().min(skip + remaining)];
            skip = 0;
            remaining -= data.len();
            combined.extend_from_slice(data);
            if is_error {
                stderr.extend_from_slice(data);
            } else {
                stdout.extend_from_slice(data);
            }
        }
        (
            json!({"output":String::from_utf8_lossy(&combined),"stdout":String::from_utf8_lossy(&stdout),
            "stderr":String::from_utf8_lossy(&stderr),"truncated":from < start}),
            end.max(from),
        )
    }
}

/// Bytes at the end that begin a UTF-8 sequence the read has not finished.
fn incomplete_tail(bytes: &[u8]) -> usize {
    for back in 1..=bytes.len().min(3) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xF0.. => 4,
            0xE0.. => 3,
            0xC0.. => 2,
            _ => 1,
        };
        return if needed > back { back } else { 0 };
    }
    0
}

async fn drain(
    mut reader: impl AsyncRead + Unpin,
    log: Arc<Mutex<Log>>,
    stderr: bool,
) -> std::io::Result<()> {
    let mut block = [0; 4096];
    loop {
        let n = reader.read(&mut block).await?;
        if n == 0 {
            let mut log = log.lock().expect("process log");
            let tail = std::mem::take(&mut log.tails[usize::from(stderr)]);
            if !tail.is_empty() { log.append(stderr, tail); }
            return Ok(());
        }
        log.lock().expect("process log").push(stderr, &block[..n]);
    }
}

#[derive(Clone)]
struct Exit {
    code: Option<i32>,
    error: Option<String>,
}

struct Job {
    id: String,
    pid: Option<u32>,
    stdin: Option<Input>,
    pty: Option<(crate::herdr::Core, crate::herdr::Terminal)>,
    stop: CancellationToken,
    done: watch::Receiver<Option<Exit>>,
    log: Arc<Mutex<Log>>,
    cursor: u64,
    unread: OutputTail,
    turn: usize,
    persist_on_release: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Job {
    fn spawn(
        mut command: CommandWrap, receipt: &Receipt, background: bool, turn: usize,
        persist_on_release: bool, checkpoint: Option<Arc<checkpoint::TerminalToken>>,
    ) -> Result<Self> {
        let id = receipt.id.clone();
        let mut child = command
            .spawn()
            .context("Could not launch terminal command")?;
        let pid = child.id();
        let stdin = child.stdin().take().map(Input::Pipe);
        let stdout = child.stdout().take().context("Missing child stdout pipe")?;
        let stderr = child.stderr().take().context("Missing child stderr pipe")?;
        let log = Arc::new(Mutex::new(Log::default()));
        let reader_log = log.clone();
        let (sender, done) = watch::channel(None);
        let stop = CancellationToken::new();
        let signal = stop.clone();
        let receipt = receipt.clone();
        tokio::spawn(async move {
            // Closing the tool future may still leave the process group terminating.
            // Keep its checkpoint lease with the worker until that outcome is observed.
            let _checkpoint = checkpoint;
            let stdout = drain(stdout, reader_log.clone(), false);
            let stderr = drain(stderr, reader_log.clone(), true);
            let drains = async { tokio::try_join!(stdout, stderr) };
            tokio::pin!(drains);
            let mut drained = false;
            let mut stopped = false;
            let result: Result<_> = async {
                // Continue to accept a stop while the shell's descendants hold
                // its pipes open. Publish completion after the final output.
                let status = loop {
                    tokio::select! {
                        status = process_leader(child.as_mut()).wait() => break status?,
                        io = &mut drains, if !drained => { io?; drained = true; },
                        _ = signal.cancelled(), if !stopped => { child.start_kill()?; stopped = true; },
                    }
                };
                if !drained {
                    if !stopped {
                        tokio::select! {
                            io = &mut drains => { io?; drained = true; },
                            _ = signal.cancelled() => { let _ = child.start_kill(); }
                        }
                    }
                    if !drained { drains.await?; }
                }
                Ok(status.code())
            }.await;
            let mut exit = match result {
                Ok(code) => Exit { code, error: None },
                Err(error) => Exit {
                    code: None,
                    error: Some(error.to_string()),
                },
            };
            if background {
                let (mut saved, _) = reader_log.lock().expect("process log").snapshot(0, false);
                saved["session_id"] = json!(receipt.id);
                saved["status"] = json!("exited");
                saved["exit_code"] = json!(exit.code);
                saved["pid"] = json!(pid);
                if let Some(reason) = &exit.error {
                    saved["error"] = json!(reason);
                }
                if let Err(e) = receipt.save(&saved) {
                    exit.error = Some(format!("Could not commit process outcome: {e}"));
                }
            }
            sender.send_replace(Some(exit));
        });
        Ok(Self {
            id,
            pid,
            stdin,
            pty: None,
            stop,
            done,
            log,
            cursor: 0,
            unread: OutputTail::default(),
            turn,
            persist_on_release,
        })
    }

    async fn wait(&mut self, seconds: u64) -> Result<bool> {
        match timeout(
            Duration::from_secs(seconds),
            self.done.wait_for(|s| s.is_some()),
        )
        .await
        {
            Ok(result) => {
                result?;
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }

    fn poll_page(&mut self, limits: OutputLimits, timed_out: Option<bool>) -> Value {
        let mut data = if self.unread.is_empty() {
            let mut data = self.result(true);
            self.unread = OutputTail::take(&mut data);
            data
        } else {
            self.describe(json!({}), self.done.borrow().as_ref())
        };
        if let Some(timed_out) = timed_out {
            // Exit may have won just after the timer. Report one observation.
            data["timed_out"] = json!(timed_out && data["status"] == "running");
        }
        self.unread.page(&mut data, limits);
        data
    }

    fn result(&mut self, incremental: bool) -> Value {
        let start = if incremental { self.cursor } else { 0 };
        let exit = self.done.borrow().clone();
        let (data, end) = self.log.lock().expect("process log").snapshot(start, exit.is_none());
        if incremental {
            self.cursor = end;
        }
        self.describe(data, exit.as_ref())
    }

    fn describe(&self, mut data: Value, exit: Option<&Exit>) -> Value {
        data["session_id"] = json!(self.id);
        data["pid"] = json!(self.pid);
        if self.pty.is_some() {
            data["terminal_id"] = json!(self.id);
        }
        data["status"] = json!(if exit.is_some() { "exited" } else { "running" });
        data["exit_code"] = json!(exit.and_then(|v| v.code));
        if let Some(error) = exit.and_then(|v| v.error.as_ref()) {
            data["error"] = json!(error);
        }
        data
    }
}

/// Owned by the gateway's engine session, scoped before a model can select a job.
pub(crate) type Terminals = Option<(crate::herdr::Core, String)>;

pub(crate) struct CheckpointLaunch {
    cwd: PathBuf,
    cwd_identity: (u64, u64),
    paths: Vec<PathBuf>,
}

impl CheckpointLaunch {
    pub(crate) fn approval_arguments(&self, mut args: Value) -> Value {
        args["workdir"] = json!(self.cwd);
        args["checkpoint_paths"] = json!(self.paths);
        args
    }
}

fn checkpoint_directory_identity(path: &Path) -> Result<(u64, u64)> {
    let directory = cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority())?;
    checkpoint::identity(&directory)?.context("The terminal working directory has no stable identity")
}

pub(crate) struct Registry {
    jobs: VecDeque<Job>,
    controls: ProcessControls,
    directory: PathBuf,
    pty_owner: Option<(crate::herdr::Core, String)>,
    checkpoint_owner: Option<String>,
    rewind_epoch: u64,
    restored_polls: VecDeque<(String, OutputTail)>,
    output_limits: OutputLimits,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
}

impl Registry {
    pub fn new(workspace: &Path, directory: &Path) -> Self {
        let safe_names = [
            "PATH",
            "HOME",
            "USER",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "SYSTEMROOT",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "TEMP",
            "TMP",
            "TMPDIR",
            "LANG",
            "LC_ALL",
            "TZ",
        ];
        let env = std::env::vars_os()
            .filter_map(|(k, v)| {
                let key = k.into_string().ok()?;
                let found = safe_names.iter().find(|name| {
                    if cfg!(windows) {
                        key.eq_ignore_ascii_case(name)
                    } else {
                        key == **name
                    }
                })?;
                Some(((*found).to_owned(), v.into_string().ok()?))
            })
            .collect();
        Self {
            jobs: VecDeque::new(),
            controls: ProcessControls::default(),
            directory: directory.into(),
            pty_owner: None,
            checkpoint_owner: None,
            rewind_epoch: 0,
            restored_polls: VecDeque::new(),
            output_limits: OutputLimits::from(&ProfileSettings::default()),
            cwd: workspace.into(),
            env,
        }
    }

    /// The terminal service binding a delegated child shares, so its PTYs belong to the parent's
    /// conversation like the parent's own.
    pub(crate) fn terminals(&self) -> Terminals { self.pty_owner.clone() }
    pub(crate) fn with_terminals(mut self, terminals: Terminals) -> Self {
        self.pty_owner = terminals;
        self.controls.owner.clone_from(&self.pty_owner);
        self
    }

    pub fn bind_terminals(&mut self, profile: &Path, conversation: &str) -> Result<()> {
        self.pty_owner = Some((crate::herdr::Core::new(profile)?, conversation.to_owned()));
        self.controls.owner.clone_from(&self.pty_owner);
        Ok(())
    }

    pub fn controls(&self) -> ProcessControls { self.controls.clone() }

    /// Default directory for new launches. Jobs already running keep the
    /// directory they were launched from.
    pub(crate) fn set_cwd(&mut self, cwd: &Path) {
        self.cwd = cwd.into();
    }

    pub(crate) fn allow_checkpoints(&mut self, session_id: &str) {
        self.checkpoint_owner = Some(session_id.into());
    }

    pub(crate) fn set_rewind_epoch(&mut self, epoch: u64) {
        self.rewind_epoch = epoch;
    }

    fn launch_directory(&self, launch: &Launch) -> Result<PathBuf> {
        let cwd = launch.workdir.as_deref().unwrap_or(&self.cwd)
            .canonicalize().context("Invalid working directory")?;
        ensure!(cwd.is_dir(), "Working directory is not a directory");
        Ok(cwd)
    }

    pub(crate) fn prepare_checkpoint(&self, request: &mut Request, context: &tools::Context) -> Result<Option<CheckpointLaunch>> {
        let Request::Launch(launch) = request else { return Ok(None) };
        let Some(paths) = &launch.checkpoint_paths else { return Ok(None) };
        ensure!(self.checkpoint_owner.is_some(), "Workspace checkpoints require an owned native conversation");
        let store = context.terminal_checkpoint_store()?;
        let cwd = self.launch_directory(launch)?;
        ensure!(cwd.starts_with(context.workspace_root()), "Checkpointed terminal commands must start inside the workspace");
        let paths = store.validate_terminal_paths(context.workspace_root(), paths)?;
        launch.checkpoint_paths = Some(paths.clone());
        let cwd_identity = checkpoint_directory_identity(&cwd)?;
        Ok(Some(CheckpointLaunch { cwd, cwd_identity, paths }))
    }

    pub fn configure_output(&mut self, profile: &ProfileSettings) {
        self.output_limits = OutputLimits::from(profile);
    }

    pub async fn invoke(
        &mut self, request: Request, turn: usize, call: &str,
        checkpoint: Option<(CheckpointLaunch, &tools::Context)>,
    ) -> Result<Value> {
        match request {
            Request::Launch(a) => self.launch(a, turn, call, checkpoint).await,
            Request::Manage(a) => self.manage(a).await,
        }
    }

    async fn launch(
        &mut self, a: Launch, turn: usize, call: &str,
        checkpoint: Option<(CheckpointLaunch, &tools::Context)>,
    ) -> Result<Value> {
        let cwd = self.launch_directory(&a)?;
        ensure!(a.checkpoint_paths.is_some() == checkpoint.is_some(), "A checkpointed launch needs workspace approval");
        if let Some((plan, _)) = &checkpoint {
            ensure!(
                cwd == plan.cwd && checkpoint_directory_identity(&cwd)? == plan.cwd_identity,
                "Working directory changed after approval"
            );
        }
        if a.background && self.jobs.len() >= MAX_JOBS {
            let i = self
                .jobs
                .iter()
                .position(|job| job.done.borrow().is_some())
                .context("Maximum running processes reached")?;
            self.jobs.remove(i);
        }
        let shell = shell()?;
        if a.pty {
            let (core, conversation) = self
                .pty_owner
                .as_ref()
                .context("Interactive terminal service unavailable")?;
            let key = if self.rewind_epoch == 0 {
                format!("{turn}:{call}")
            } else {
                format!("rewind:{}:{turn}:{call}", self.rewind_epoch)
            };
            let args = vec![
                shell.to_string_lossy().into_owned(),
                "--noprofile".into(),
                "--norc".into(),
                "-c".into(),
                a.command,
            ];
            let mut pending = pty::PendingLaunch::new(core, core.agent_launch_id(conversation, &key)?)?;
            let id = core
                .launch_agent_pty_for_turn(conversation, &key, &cwd, &args, (!a.persist_on_release).then_some(turn))
                .await?;
            let controls = self.controls.clone();
            let job = self.pty_job(&id).await?;
            job.turn = turn;
            job.persist_on_release = a.persist_on_release;
            controls.register(job, &cwd, args.last().context("Missing command")?);
            pending.attached();
            return Ok(job.result(false));
        }
        let state = if a.background {
            None
        } else {
            Some(tempfile::NamedTempFile::new()?)
        };
        let argv = first_to_end(vec![shell.into_os_string()]);
        let mut command = CommandWrap::with_new(&argv[0], |cmd| {
            cmd.args(&argv[1..])
                .env_clear()
                .envs(&self.env)
                .current_dir(&cwd)
                .stdin(if a.background {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd.args(["--noprofile", "--norc", "-c"]);
            if let Some(file) = &state {
                cmd.arg(FOREGROUND)
                    .arg("mercury")
                    .arg(&a.command)
                    .arg(bash_path(file.path()));
            } else {
                cmd.arg(&a.command);
            }
        });
        wrap_process_group(&mut command);
        let (receipt, fresh) = Receipt::claim(&self.directory, self.rewind_epoch, turn, call, &a)?;
        if !fresh {
            if let Some(job) = self.jobs.iter_mut().find(|j| j.id == receipt.id) {
                return Ok(job.result(false));
            }
            return Ok(receipt.read()?.unwrap_or_else(|| receipt.unknown()));
        }
        let checkpoint = if let Some((plan, context)) = checkpoint {
            let captured = (|| -> Result<(&checkpoint::Store, checkpoint::TerminalToken)> {
                let store = context.terminal_checkpoint_store()?;
                let owner = self.checkpoint_owner.as_deref().context("Checkpoint owner is unavailable")?;
                let token = store.begin_terminal(context.workspace_root(), owner, turn, call, &plan.paths)?;
                Ok((store, token))
            })();
            match captured {
                Ok((store, token)) => Some((store, Arc::new(token))),
                Err(error) => {
                    receipt.save(&json!({"session_id":receipt.id,"status":"failed","error":format!("{error:#}")}))?;
                    return Err(error);
                }
            }
        } else {
            None
        };
        let lease = checkpoint.as_ref().map(|(_, lease)| lease.clone());
        let mut job = match Job::spawn(command, &receipt, a.background, turn, a.persist_on_release, lease) {
            Ok(job) => job,
            Err(error) => {
                receipt.save(&json!({"session_id":receipt.id,"status":"failed","error":format!("{error:#}")}))?;
                return Err(error);
            }
        };
        if a.background {
            let result = json!({"session_id":job.id,"pid":job.pid,"status":"running","cwd":cwd});
            self.controls.register(&job, &cwd, &a.command);
            self.jobs.push_back(job);
            return Ok(result);
        }
        let finished = tokio::select! {
            biased;
            _ = crate::hosted_effects::cancelled() => {
                job.stop.cancel();
                // The job's waiter reports completion after the process has been reaped.
                drop(job.done.wait_for(|status| status.is_some()).await?);
                return Ok(job.result(false));
            }
            finished = job.wait(a.timeout.unwrap_or(180)) => finished?,
        };
        if !finished {
            job.stop.cancel();
            ensure!(
                job.wait(10).await?,
                "Timed-out command is still terminating"
            );
        }
        let mut result = job.result(false);
        if !finished {
            result["timed_out"] = json!(true);
        }
        if let Some((store, token)) = checkpoint {
            result["checkpoint_id"] = json!(token.id);
            result["checkpoint_ready"] = json!(false);
            if finished && result["exit_code"].is_number() && result["error"].is_null() {
                match store.finish_terminal(&token) {
                    Ok(Some(saved)) => result["checkpoint_ready"] = json!(saved.state == "ready"),
                    Ok(None) => {
                        if let Some(object) = result.as_object_mut() {
                            object.remove("checkpoint_id");
                            object.remove("checkpoint_ready");
                        }
                    }
                    Err(error) => result["checkpoint_error"] = json!(format!("{error:#}")),
                }
            }
        }
        if finished && let Some(file) = state {
            match load_state(file) {
                Ok(Some((cwd_after, env))) => {
                    self.env = env;
                    if a.workdir.is_none() {
                        self.cwd = cwd_after;
                    }
                }
                Ok(None) => {}
                Err(error) if a.checkpoint_paths.is_some() => result["shell_state_error"] = json!(format!("{error:#}")),
                Err(error) => return Err(error),
            }
        }
        result["cwd"] = json!(if a.workdir.is_some() { &cwd } else { &self.cwd });
        receipt.save(&result)?;
        Ok(result)
    }

    async fn pty_job(&mut self, id: &str) -> Result<&mut Job> {
        if let Some(i) = self.jobs.iter().position(|j| j.id == id) {
            return Ok(&mut self.jobs[i]);
        }
        let (core, owner) = self
            .pty_owner
            .as_ref()
            .context("Interactive terminal service unavailable")?;
        let terminal = core
            .lookup(id)?
            .filter(|t| t.conversation_id.as_ref() == Some(owner))
            .context("Process not found in this conversation")?;
        let job = Job::attach(core.clone(), terminal).await?;
        if self.jobs.len() >= MAX_JOBS {
            let i = self
                .jobs
                .iter()
                .position(|j| j.done.borrow().is_some())
                .context("Maximum running processes reached")?;
            self.jobs.remove(i);
        }
        self.jobs.push_back(job);
        Ok(self.jobs.back_mut().unwrap())
    }

    async fn manage(&mut self, a: Manage) -> Result<Value> {
        if matches!(a.action, Action::List) {
            return Ok(json!({"processes":self.controls.list().await?}));
        }
        let limits = self.output_limits;
        let id = a.session_id.as_deref().context("session_id is required")?;
        if crate::herdr::valid_id(id) {
            let controls = self.controls.clone();
            let job = self.pty_job(id).await?;
            return Self::manage_job(job, a, limits, &controls).await;
        }
        let token = id.strip_prefix("proc_").unwrap_or(id);
        ensure!(!token.is_empty(), "Empty process ID");
        let mut matches = self.jobs.iter_mut().filter(|job| {
            job.id
                .strip_prefix("proc_")
                .is_some_and(|s| s.starts_with(token))
        });
        let Some(job) = matches.next() else {
            if matches!(a.action, Action::Wait | Action::Log | Action::Poll)
                && let Ok(receipt) = Receipt::for_id(&self.directory, id)
                && let Some(mut saved) = receipt.read()?
            {
                if matches!(a.action, Action::Log) {
                    return Ok(log_page(&saved, &a, limits));
                }
                let tail = if let Some((_, tail)) = self.restored_polls.iter_mut().find(|(key, _)| key == id) {
                    tail
                } else {
                    if self.restored_polls.len() == MAX_JOBS { self.restored_polls.pop_front(); }
                    self.restored_polls.push_back((id.to_owned(), OutputTail::take(&mut saved)));
                    &mut self.restored_polls.back_mut().unwrap().1
                };
                if matches!(a.action, Action::Wait) { saved["timed_out"] = json!(false); }
                tail.page(&mut saved, limits);
                return Ok(saved);
            }
            bail!("Process not found in this conversation");
        };
        ensure!(matches.next().is_none(), "Ambiguous process ID");
        Self::manage_job(job, a, limits, &self.controls).await
    }

    async fn manage_job(job: &mut Job, a: Manage, limits: OutputLimits, controls: &ProcessControls) -> Result<Value> {
        match a.action {
            Action::List => unreachable!(),
            Action::Poll => Ok(job.poll_page(limits, None)),
            Action::Log => Ok(log_page(&job.result(false), &a, limits)),
            Action::Wait => {
                let finished = tokio::select! {
                    biased;
                    _ = crate::hosted_effects::cancelled() => return Ok(job.poll_page(limits, Some(true))),
                    result = job.wait(a.timeout.unwrap_or(30)) => result?,
                };
                let mut observed = job.poll_page(limits, Some(!finished));
                if observed["timed_out"] == true && controls.reserve_completion(job) {
                    observed["completion_reserved"] = json!(true);
                }
                Ok(observed)
            }
            Action::Kill => {
                if job.done.borrow().is_none() {
                    if let Some((core, t)) = &job.pty {
                        core.kill(t).await?;
                    } else {
                        job.stop.cancel();
                    }
                    ensure!(job.wait(10).await?, "Process termination pending");
                }
                Ok(job.poll_page(limits, None))
            }
            Action::Close => {
                if let Some(Input::Pty(input)) = job.stdin.as_mut() {
                    input.lock().await.send(&[4]).await?;
                    job.stdin.take();
                } else {
                    job.stdin.take();
                }
                Ok(json!({"session_id":job.id,"status":"stdin_closed"}))
            }
            Action::Write | Action::Submit => {
                let input = job.stdin.as_mut().context("Process stdin is closed")?;
                let mut bytes = a.data.unwrap_or_default().into_bytes();
                if matches!(a.action, Action::Submit) {
                    bytes.push(if job.pty.is_some() { b'\r' } else { b'\n' });
                }
                timeout(Duration::from_secs(5), input.write(&bytes))
                    .await
                    .context(
                        "Timed out writing stdin; input may have been partially delivered",
                    )??;
                Ok(json!({"session_id":job.id,"bytes_written":bytes.len()}))
            }
        }
    }
}

#[derive(Clone, Copy)]
struct OutputLimits { bytes: usize, lines: usize, columns: usize }

impl From<&ProfileSettings> for OutputLimits {
    fn from(settings: &ProfileSettings) -> Self {
        Self { bytes:settings.tool_output_bytes, lines:settings.tool_output_lines, columns:settings.tool_output_line_length }
    }
}

impl OutputLimits {
    fn prefix(self, text: &str, budget: usize) -> usize {
        let (mut length, mut encoded, mut columns, mut lines) = (0, 0, 0, 1);
        for ch in text.chars() {
            if lines > self.lines || ch != '\n' && columns == self.columns { break; }
            encoded += match ch { '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2, c if c < ' ' => 6, c => c.len_utf8() };
            if encoded > budget { break; }
            length += ch.len_utf8();
            if ch == '\n' { lines += 1; columns = 0; } else { columns += 1; }
        }
        length
    }
}

const OUTPUT_FIELDS: [&str; 3] = ["output", "stdout", "stderr"];

#[derive(Default)]
struct OutputTail([String; 3]);

impl OutputTail {
    fn take(data: &mut Value) -> Self {
        Self(OUTPUT_FIELDS.map(|field| match data[field].take() { Value::String(s) => s, _ => String::new() }))
    }

    fn is_empty(&self) -> bool { self.0.iter().all(String::is_empty) }

    fn page(&mut self, data: &mut Value, limits: OutputLimits) {
        for field in OUTPUT_FIELDS { data[field] = json!(""); }
        data["more_output"] = json!(false);
        let fields = self.0.iter().filter(|text| !text.is_empty()).count().max(1);
        let budget = limits.bytes.saturating_sub(data.to_string().len()) / fields;
        for (field, text) in OUTPUT_FIELDS.into_iter().zip(&mut self.0) {
            let cut = limits.prefix(text, budget);
            data[field] = Value::String(text.drain(..cut).collect());
        }
        data["more_output"] = json!(!self.is_empty());
    }
}

fn log_page(data: &Value, a: &Manage, limits: OutputLimits) -> Value {
    let text = data["output"].as_str().unwrap_or_default();
    let lines: Vec<_> = text.lines().collect();
    let limit = a.limit.unwrap_or(200);
    let offset = a
        .offset
        .map(|n| {
            if n < 0 {
                lines.len().saturating_sub(n.unsigned_abs() as usize)
            } else {
                n as usize
            }
        })
        .unwrap_or_else(|| lines.len().saturating_sub(limit));
    let output = lines
        .iter()
        .skip(offset)
        .take(limit)
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let mut page = json!({"session_id":data["session_id"],"status":data["status"],"exit_code":data["exit_code"],
        // Reserve enough room for either the numeric continuation or null at the end.
        "output":"","offset":offset,"total_lines":lines.len(),"truncated":data["truncated"],"next_byte_offset":output.len().max(1000)});
    let start = output.floor_char_boundary(a.byte_offset.unwrap_or(0).min(output.len()));
    let cut = start + limits.prefix(&output[start..], limits.bytes.saturating_sub(page.to_string().len()));
    page["output"] = json!(&output[start..cut]);
    page["next_byte_offset"] = if cut < output.len() {json!(cut)} else {Value::Null};
    page
}

// Windows JobObject waits for the whole job. These callers track the leader's
// exit and keep the outer job for stopping descendants and cleanup.
pub(crate) fn process_leader(child: &mut dyn ChildWrapper) -> &mut dyn ChildWrapper {
    #[cfg(windows)]
    {
        // Peel layers (our drop guard, then the JobObject) until the
        // native child, whose `inner_mut` returns itself. The wrapper
        // chain is acyclic and ends in the native child. Capture the
        // outer pointer before the mutable borrow so the identity
        // check does not reborrow `child` while `inner` is live.
        let child_ptr: *const dyn ChildWrapper = child;
        let inner = child.inner_mut();
        if std::ptr::addr_eq(inner as *const dyn ChildWrapper, child_ptr) {
            inner
        } else {
            process_leader(inner)
        }
    }
    #[cfg(not(windows))]
    child
}

pub(crate) fn wrap_process_group(command: &mut CommandWrap) {
    command.wrap(KillOnDrop);
    group::wrap(command);
}

#[cfg(windows)]
#[path = "processes/shell.windows.rs"]
mod windows_shell;

#[cfg(windows)]
pub(crate) use windows_shell::shell;

#[cfg(unix)]
pub(crate) fn shell() -> Result<PathBuf> {
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
        .context("Local agent commands require Bash")
}

/// A path the way Git Bash accepts it: without the `\\?\` prefix, and with forward slashes
/// on Windows where Git Bash reads `?` as a wildcard and drops backslashes.
pub(crate) fn bash_path(path: &Path) -> std::ffi::OsString {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(share) = s.strip_prefix(r"\\?\UNC\") {
            return format!("//{}", share.replace('\\', "/")).into();
        }
        s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/").into()
    }
    #[cfg(not(windows))]
    path.into()
}

// Pass the user command and state path as separate argv entries. Snapshot only
// data (cwd and exported variables). Never source a previous command's output.
const FOREGROUND: &str = r#"readonly __mercury_state="$2"
__mercury_save() {
    {
        if [[ -n ${MSYSTEM-} || $OSTYPE == msys* ]]; then
            printf '%s\0' "$(pwd -W)"
        else
            printf '%s\0' "$(pwd -P)"
        fi
        while IFS= read -r name; do
            case "$name" in
                PWD|OLDPWD|SHLVL|_) continue ;;
                PATH) if [[ $OSTYPE == msys* ]]; then printf '%s=%s\0' PATH "$(/usr/bin/cygpath -wp "$PATH")"; continue; fi ;;
            esac
            printf '%s=%s\0' "$name" "${!name}"
        done < <(compgen -e)
    } > "$__mercury_state"
}
trap '__mercury_save' EXIT
eval "$1"
"#;

fn load_state(
    file: tempfile::NamedTempFile,
) -> Result<Option<(PathBuf, BTreeMap<String, String>)>> {
    let mut raw = Vec::new();
    file.reopen()?.take(1_048_577).read_to_end(&mut raw)?;
    if raw.is_empty() || raw.len() > 1_048_576 || raw.last() != Some(&0) {
        return Ok(None);
    }
    let mut fields = raw.split(|&b| b == 0);
    let cwd = PathBuf::from(String::from_utf8_lossy(fields.next().unwrap_or_default()).as_ref());
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Ok(None);
    }
    let mut env = BTreeMap::new();
    for field in fields {
        let Ok(pair) = std::str::from_utf8(field) else {
            continue;
        };
        if let Some((key, value)) = pair.split_once('=')
            && !key.is_empty()
        {
            env.insert(key.to_owned(), value.to_owned());
        }
    }
    Ok(Some((cwd, env)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_directory_changes_the_default_for_new_launches() -> Result<()> {
        let home = tempfile::tempdir()?;
        let next = home.path().join("next");
        std::fs::create_dir(&next)?;
        let mut session = crate::Session::open_in(home.path(), home.path())?;
        session.enable_local_processes("cwd-test")?;
        session.set_workspace_root(&next)?;
        assert_eq!(session.workspace_root(), next.canonicalize()?);
        assert!(session.set_workspace_root(&next.join("missing")).is_err());
        assert_eq!(session.workspace_root(), next.canonicalize()?);
        let registry = session.processes.as_ref().unwrap();
        let mut launch: Launch = serde_json::from_value(json!({"command":"pwd"}))?;
        assert_eq!(registry.launch_directory(&launch)?, next.canonicalize()?);
        launch.workdir = Some(home.path().to_path_buf());
        assert_eq!(registry.launch_directory(&launch)?, home.path().canonicalize()?);
        Ok(())
    }

    #[test]
    fn commands_register_process_group_cleanup() {
        let mut command = CommandWrap::with_new("unused", |_| {});
        wrap_process_group(&mut command);

        assert!(command.has_wrap::<KillOnDrop>());
        assert!(command.has_wrap::<group::GroupKillOnDrop>());
        #[cfg(unix)]
        assert!(command.has_wrap::<process_wrap::tokio::ProcessGroup>());
        #[cfg(windows)]
        {
            assert!(command.has_wrap::<process_wrap::tokio::JobObject>());
            assert_eq!(
                command.get_wrap::<process_wrap::tokio::CreationFlags>().map(|flags| flags.0),
                Some(windows::Win32::System::Threading::CREATE_NO_WINDOW.0),
            );
        }
    }

    #[test]
    fn a_delegated_child_shares_its_parents_terminal_service() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = Registry::new(dir.path(), dir.path());
        parent.bind_terminals(dir.path(), "conversation-1").unwrap();
        let child = Registry::new(dir.path(), &dir.path().join("child")).with_terminals(parent.terminals());
        assert_eq!(child.terminals().map(|(_, conversation)| conversation).as_deref(), Some("conversation-1"));
        assert!(child.controls().owner.is_some(), "PTY launches have an owner");
    }

    #[test]
    fn incremental_output_never_splits_a_character_between_polls() {
        let mut log = Log::default();
        let text = "héllo 😀".as_bytes();
        let split = text.len() - 2;
        log.push(false, &text[..split]);
        let (first, cursor) = log.snapshot(0, true);
        log.push(false, &text[split..]);
        let (second, _) = log.snapshot(cursor, true);
        let joined = format!(
            "{}{}",
            first["output"].as_str().unwrap(),
            second["output"].as_str().unwrap()
        );
        assert_eq!(joined, "héllo 😀");
        // A finished process reports every byte it wrote.
        let mut ended = Log::default();
        ended.push(false, &text[..split]);
        assert_eq!(ended.snapshot(0, false).1, split as u64);
    }

    #[test]
    fn a_partial_character_survives_three_reads_and_an_interleaved_stream() {
        let mut log = Log::default();
        let emoji = "😀".as_bytes();
        log.push(false, &emoji[..1]);
        log.push(true, b"notice");
        let (notice, cursor) = log.snapshot(0, true);
        assert_eq!(notice["stderr"], "notice");
        assert_eq!(notice["stdout"], "");
        log.push(false, &emoji[1..2]);
        let (waiting, next) = log.snapshot(cursor, true);
        assert_eq!(waiting["output"], "");
        log.push(false, &emoji[2..]);
        let (done, _) = log.snapshot(next, false);
        assert_eq!(done["stdout"], "😀");
        assert_eq!(done["output"], "😀");
    }

    pub(super) async fn call(r: &mut Registry, name: &str, args: Value) -> Result<Value> {
        static CALL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = CALL
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .to_string();
        r.invoke(Request::parse(name, args)?, 0, &id, None).await
    }

    #[test]
    fn invalid_persistence_and_notifications_fail_closed() {
        assert!(Request::parse("terminal", json!({"command":"sleep 1","persist_on_release":true})).is_err());
        assert!(Request::parse("terminal", json!({"command":"sleep 1","background":true,"persist_on_release":true})).is_ok());
        assert!(Request::parse("terminal", json!({"command":"sleep 1","background":true,"notify_on_complete":true})).is_err());
        assert!(Request::parse("terminal", json!({"command":"sleep 1","background":true,"pty":true,"persist_on_release":true})).is_ok());
    }

    #[tokio::test]
    async fn hosted_turn_refuses_persistent_terminal_jobs() {
        let cancel = CancellationToken::new();
        let result = crate::hosted_effects::drive(
            Some(chrono::Utc::now().timestamp_millis() + 30_000),
            &cancel,
            async {
                for pty in [false, true] {
                    let error = Request::parse("terminal", json!({
                        "command":"sleep 1","background":true,"pty":pty,"persist_on_release":true
                    })).err().unwrap();
                    assert!(error.to_string().contains("Hosted terminal jobs must stop"));
                    assert!(Request::parse("terminal", json!({
                        "command":"sleep 1","background":true,"pty":pty,"persist_on_release":false
                    })).is_ok());
                }
            },
        ).await;
        assert_eq!(result.unwrap(), Some(()));
    }

    #[tokio::test]
    async fn abandoned_turn_releases_only_its_nonpersistent_jobs() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let mut registry = Registry::new(workspace.path(), workspace.path());
        let launch = || Request::parse("terminal", json!({"command":"read -r forever","background":true}));
        let earlier = registry.invoke(launch()?, 1, "earlier", None).await?["session_id"].as_str().unwrap().to_owned();
        let abandoned = registry.invoke(launch()?, 2, "abandoned", None).await?["session_id"].as_str().unwrap().to_owned();
        let persistent = registry.invoke(Request::parse("terminal", json!({"command":"read -r forever","background":true,"persist_on_release":true}))?, 2, "persistent", None).await?["session_id"].as_str().unwrap().to_owned();
        let controls = registry.controls();
        drop(controls.clone()); // Releasing a viewer/control handle is not agent release.
        assert_eq!(controls.release_turn(2).await?, 1);
        let rows = controls.list().await?;
        assert_eq!(rows.iter().find(|row| row["session_id"] == abandoned).unwrap()["status"], "exited");
        assert_eq!(rows.iter().find(|row| row["session_id"] == earlier).unwrap()["status"], "running");
        assert_eq!(rows.iter().find(|row| row["session_id"] == persistent).unwrap()["status"], "running");
        assert_eq!(controls.stop().await?, 2, "explicit stop includes a persistent job");
        Ok(())
    }

    #[tokio::test]
    async fn foreground_preserves_state_and_reports_streams_and_nonzero_exit() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        std::fs::create_dir(workspace.path().join("next"))?;
        let mut r = Registry::new(workspace.path(), workspace.path());
        let one=call(&mut r,"terminal",json!({"command":"cd next && export HGR_TEST_STATE=remembered; printf first; printf second >&2; exit 7"})).await?;
        assert_eq!(one["exit_code"], 7, "{one}");
        assert_eq!(one["stdout"], "first");
        assert_eq!(one["stderr"], "second");
        assert_eq!(
            Path::new(one["cwd"].as_str().unwrap()).file_name().unwrap(),
            "next"
        );
        let two = call(
            &mut r,
            "terminal",
            json!({"command":r#"printf '%s:%s' "$HGR_TEST_STATE" "${PWD##*/}""#}),
        )
        .await?;
        assert_eq!(two["stdout"], "remembered:next", "{two}");
        Ok(())
    }

    #[tokio::test]
    async fn terminal_can_run_without_selecting_checkpoint_files() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let profile = tempfile::tempdir()?;
        let context = tools::Context::new(workspace.path())?
            .with_checkpoints(profile.path(), true, 10)?;
        let mut registry = Registry::new(workspace.path(), profile.path());
        registry.allow_checkpoints("session");

        let mut invalid = Request::parse(
            "terminal",
            json!({"command":"printf ready", "checkpoint_paths":["."]}),
        )?;
        let error = registry
            .prepare_checkpoint(&mut invalid, &context)
            .err()
            .context("The workspace root cannot be checkpointed as a file")?;
        let message = format!("{error:#}");
        assert!(message.contains("Checkpoint must name a workspace file"), "{message}");
        assert!(message.contains("pass []"), "{message}");

        let mut read = Request::parse(
            "terminal",
            json!({"command":"printf ready", "checkpoint_paths":[]}),
        )?;
        let checkpoint = registry.prepare_checkpoint(&mut read, &context)?;
        assert!(checkpoint.is_none());
        let result = registry.invoke(read, 0, "read", None).await?;
        assert_eq!(result["stdout"], "ready", "{result}");
        assert_eq!(result["exit_code"], 0, "{result}");
        assert!(result.get("checkpoint_id").is_none(), "{result}");

        let mut write = Request::parse(
            "terminal",
            json!({"command":"printf saved > note.txt", "checkpoint_paths":["note.txt"]}),
        )?;
        let plan = registry.prepare_checkpoint(&mut write, &context)?
            .context("An explicit file still needs a checkpoint")?;
        let result = registry.invoke(write, 0, "write", Some((plan, &context))).await?;
        assert_eq!(result["checkpoint_ready"], true, "{result}");
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn foreground_finishes_when_its_leader_exits_and_output_is_closed() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let mut registry = Registry::new(workspace.path(), workspace.path());
        let result = call(
            &mut registry,
            "terminal",
            json!({
                "command": "sleep 30 </dev/null >/dev/null 2>&1 & printf finished",
                "timeout": 8,
            }),
        ).await?;
        assert_eq!(result["exit_code"], 0, "{result}");
        assert_eq!(result["stdout"], "finished");
        Ok(())
    }

    #[tokio::test]
    async fn polling_and_log_pages_keep_the_tail_of_long_lines_across_restart() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let settings = ProfileSettings {tool_output_line_length:40, tool_output_bytes:512, ..Default::default()};
        let mut live = Registry::new(workspace.path(), workspace.path());
        live.configure_output(&settings);
        let text = "x".repeat(121);
        let launch = call(&mut live,"terminal",json!({"command":format!("printf %s {text}"),"background":true})).await?;
        let id = &launch["session_id"];
        for process in [&mut live, &mut Registry::new(workspace.path(),workspace.path())] {
            process.configure_output(&settings);
            let mut output = String::new();
            for action in ["wait","poll","poll","poll"] {
                let page = call(process,"process_manage",json!({"action":action,"session_id":id,"timeout":5})).await?;
                let shown: Value = serde_json::from_str(&settings.bound_tool_result(page.to_string()))?;
                output.push_str(shown["output"].as_str().expect("missing visible output"));
            }
            assert_eq!(output,text);
            let mut position = 0;
            let mut log = String::new();
            loop {
                let page = call(process,"process_manage",json!({"action":"log","session_id":id,"offset":0,"byte_offset":position})).await?;
                let shown: Value = serde_json::from_str(&settings.bound_tool_result(page.to_string()))?;
                log.push_str(shown["output"].as_str().expect("missing log output"));
                let Some(next) = shown["next_byte_offset"].as_u64() else { break };
                assert!(next > position);
                position = next;
            }
            assert_eq!(log,text);
        }

        let settings = ProfileSettings {tool_output_line_length:32, tool_output_bytes:512, ..Default::default()};
        let core = crate::herdr::Core::new(workspace.path())?;
        let id = core.agent_launch_id("chat", "7:call")?;
        let terminal = serde_json::from_value(json!({"id":id,"cwd":workspace.path(),"shell":"sh","name":"fixture",
            "conversation_id":"chat","tool_call_id":"7:call"}))?;
        let (_, done) = watch::channel(Some(Exit {code:Some(0), error:None}));
        let log = Arc::new(Mutex::new(Log::default()));
        log.lock().unwrap().push(false, text.as_bytes());
        let job = Job {id:id.clone(), pid:Some(42), stdin:None, pty:Some((core.clone(), terminal)),
            stop:CancellationToken::new(), done, log, cursor:0, unread:OutputTail::default(), turn:7, persist_on_release:false};
        let mut pty = Registry::new(workspace.path(), workspace.path()).with_terminals(Some((core,"chat".into())));
        pty.configure_output(&settings);
        pty.jobs.push_back(job);
        let (mut next_id, mut output) = (id.clone(), String::new());
        for _ in 0..10 {
            let page = call(&mut pty,"process_manage",json!({"action":"poll","session_id":next_id})).await?;
            let encoded = settings.bound_tool_result(page.to_string());
            assert!(encoded.len() <= settings.tool_output_bytes);
            let shown: Value = serde_json::from_str(&encoded)?;
            assert_eq!(shown["session_id"], id);
            assert_eq!(shown["terminal_id"], id);
            assert_eq!(shown["exit_code"], 0);
            next_id = shown["session_id"].as_str().expect("missing continuation ID").to_owned();
            output.push_str(shown["output"].as_str().expect("missing PTY output"));
            if shown["more_output"] == false { break; }
        }
        assert_eq!(output, text);
        let oversized = json!({"session_id":id,"terminal_id":id,"output":vec!["x".repeat(32); 30]});
        assert!(settings.bound_tool_result(oversized.to_string()).len() <= settings.tool_output_bytes);
        Ok(())
    }

    #[test]
    fn the_last_log_page_keeps_its_output_when_the_byte_budget_is_exact() -> Result<()> {
        let settings = ProfileSettings {tool_output_bytes:512, ..Default::default()};
        let text = format!("{}xxxxx", "\u{1}".repeat(61));
        let data = json!({"session_id":"proc_fixture","status":"exited","exit_code":0,
            "output":text,"truncated":false});
        let (mut position, mut output) = (0, String::new());
        loop {
            let Request::Manage(request) = Request::parse("process_manage", json!({"action":"log","session_id":"proc_fixture","byte_offset":position}))?
                else { unreachable!() };
            let page = log_page(&data, &request, OutputLimits::from(&settings));
            let shown: Value = serde_json::from_str(&settings.bound_tool_result(page.to_string()))?;
            assert_eq!(shown["session_id"], "proc_fixture");
            output.push_str(shown["output"].as_str().context("Missing visible output")?);
            let Some(next) = shown["next_byte_offset"].as_u64() else { break };
            assert!(next > position);
            position = next;
        }
        assert_eq!(output, text);
        Ok(())
    }

    #[tokio::test]
    async fn background_is_private_pipe_with_incremental_output_and_eof() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let mut owner = Registry::new(workspace.path(), workspace.path());
        let other_session = tempfile::tempdir()?;
        let mut foreign = Registry::new(workspace.path(), other_session.path());
        let started=call(&mut owner,"terminal",json!({"background":true,"command":r#"[[ ! -t 0 ]] || exit 8; printf 'ready\n'; while IFS= read -r line; do printf '<%s>\n' "$line"; done; printf 'eof' >&2; exit 3"#})).await?;
        let id = started["session_id"].as_str().unwrap();
        assert!(
            call(
                &mut foreign,
                "process_manage",
                json!({"action":"poll","session_id":id})
            )
            .await
            .is_err()
        );
        let mut ready = String::new();
        timeout(Duration::from_secs(15), async {
            while !ready.contains("ready") {
                let poll = call(
                    &mut owner,
                    "process_manage",
                    json!({"action":"poll","session_id":id}),
                )
                .await?;
                ready.push_str(poll["output"].as_str().unwrap());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        call(
            &mut owner,
            "process_manage",
            json!({"action":"write","session_id":id,"data":"foo"}),
        )
        .await?;
        call(
            &mut owner,
            "process_manage",
            json!({"action":"submit","session_id":id,"data":"bar"}),
        )
        .await?;
        call(
            &mut owner,
            "process_manage",
            json!({"action":"close","session_id":id}),
        )
        .await?;
        let result = call(
            &mut owner,
            "process_manage",
            json!({"action":"wait","session_id":id,"timeout":15}),
        )
        .await?;
        assert_eq!(result["exit_code"], 3, "{result}");
        assert_eq!(result["stdout"], "<foobar>\n");
        assert_eq!(result["stderr"], "eof");
        let poll = call(
            &mut owner,
            "process_manage",
            json!({"action":"poll","session_id":id}),
        )
        .await?;
        assert_eq!(poll["output"], "");
        Ok(())
    }

    #[tokio::test]
    async fn kill_ends_a_waiting_process() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let mut r = Registry::new(workspace.path(), workspace.path());
        let job = call(
            &mut r,
            "terminal",
            json!({"command":"read -r forever","background":true}),
        )
        .await?;
        let killed = call(
            &mut r,
            "process_manage",
            json!({"action":"kill","session_id":job["session_id"]}),
        )
        .await?;
        assert_eq!(killed["status"], "exited");
        assert_ne!(killed["exit_code"], 0);
        Ok(())
    }
    #[tokio::test]
    async fn retry_uses_durable_claim_and_completed_receipt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let args = json!({"command":"printf once >> effect; printf job-output","background":true});
        let mut owner = Registry::new(dir.path(), dir.path());
        let started = owner
            .invoke(Request::parse("terminal", args.clone())?, 3, "call-A", None)
            .await?;
        let id = started["session_id"].as_str().unwrap();
        let done = call(
            &mut owner,
            "process_manage",
            json!({"action":"wait","session_id":id,"timeout":15}),
        )
        .await?;
        assert_eq!(done["exit_code"], 0, "{done}");
        drop(owner);
        let mut restarted = Registry::new(dir.path(), dir.path());
        let replay = restarted
            .invoke(Request::parse("terminal", args.clone())?, 3, "call-A", None)
            .await?;
        assert_eq!(replay["session_id"], id);
        assert_eq!(replay["output"], "job-output");
        assert_eq!(std::fs::read(dir.path().join("effect"))?, b"once");
        let conflict = Request::parse(
            "terminal",
            json!({"command":"echo other","background":true}),
        )?;
        assert!(restarted.invoke(conflict, 3, "call-A", None).await.is_err());
        std::fs::remove_file(
            dir.path()
                .join("process-results")
                .join(format!("{id}.json")),
        )?;
        let unknown = restarted
            .invoke(Request::parse("terminal", args)?, 3, "call-A", None)
            .await?;
        assert_eq!(unknown["status"], "unknown");
        assert_eq!(std::fs::read(dir.path().join("effect"))?, b"once");

        restarted.set_rewind_epoch(4);
        let next = json!({"command":"printf next >> effect"});
        let applied = restarted.invoke(Request::parse("terminal", next.clone())?, 3, "call-A", None).await?;
        assert_eq!(applied["exit_code"], 0, "{applied}");
        assert_ne!(applied["session_id"], id);

        let mut reopened = Registry::new(dir.path(), dir.path());
        reopened.set_rewind_epoch(4);
        let retry = reopened.invoke(Request::parse("terminal", next)?, 3, "call-A", None).await?;
        assert_eq!(retry["session_id"], applied["session_id"]);
        assert_eq!(std::fs::read(dir.path().join("effect"))?, b"oncenext");
        Ok(())
    }

    #[test]
    fn terminal_spec_omits_checkpoint_paths_when_checkpoints_are_disabled() {
        let disabled = specs(false);
        assert!(
            disabled[0]["function"]["parameters"]["properties"]
                .get("checkpoint_paths")
                .is_none(),
            "checkpoint_paths must not be advertised when workspace checkpoints are disabled"
        );
        let enabled = specs(true);
        let field = enabled[0]["function"]["parameters"]["properties"]
            .get("checkpoint_paths")
            .expect("checkpoint_paths must be advertised when workspace checkpoints are enabled");
        assert_eq!(field["minItems"], 0);
        assert!(
            field["description"]
                .as_str()
                .is_some_and(|desc| desc.contains("Omit")),
            "description should instruct models to omit checkpoint_paths when not modifying workspace files"
        );
        assert!(is_recognized_terminal_spec(&disabled[0]));
        assert!(is_recognized_terminal_spec(&enabled[0]));
        let mut previous = enabled[0].clone();
        let paths = &mut previous["function"]["parameters"]["properties"]["checkpoint_paths"];
        paths["minItems"] = json!(1);
        paths["description"] = json!("Optional. Omit unless this foreground command will modify specific workspace-relative UTF-8 files for rollback (never pass empty strings or directory paths like '.').");
        assert!(is_recognized_terminal_spec(&previous));
        let mut legacy = previous;
        legacy["function"]["parameters"]["properties"]["checkpoint_paths"]["description"] =
            json!("With workspace checkpoints enabled, select workspace-relative UTF-8 files for a foreground command's rollback.");
        assert!(is_recognized_terminal_spec(&legacy));
        let mut unrecognized = enabled[0].clone();
        unrecognized["function"]["description"] = json!("tampered");
        assert!(!is_recognized_terminal_spec(&unrecognized));
    }
}
