//! Linux: a command that the terminal tool, a scheduled script or a composer command starts gets the
//! highest OOM score before it runs, so that in a full memory cgroup the kernel ends it before it ends
//! Mercury.
//!
//! Without this, a command inherits Mercury's score and the kernel ends the largest process. Mercury
//! is small, so one command that starts many smaller processes then gets Mercury ended.

/// Bash raises its own score and then replaces itself with the command, so the PID, the process
/// group, the exit status and the signals do not change. POSIX mode makes it skip `BASH_ENV`, so that
/// file still runs once. It leaves that mode again unless the caller exported `POSIXLY_CORRECT`.
/// A refused write does not stop the command.
///
/// Two settings that a caller exports through `SHELLOPTS` show: `posix` is lost, and `xtrace` or
/// `verbose` also prints these lines.
#[cfg(target_os = "linux")]
const RAISE: &str = r#"[[ $(compgen -e POSIXLY_CORRECT) ]] || set +o posix; echo 1000 2>/dev/null >|/proc/self/oom_score_adj || :; exec "$@""#;

/// Takes a program with its arguments and returns the program and arguments to start. Other
/// arguments can be appended to the result. Outside Linux, or without Bash, the command is unchanged.
pub(crate) fn first_to_end<T: From<String>>(argv: Vec<T>) -> Vec<T> {
    #[cfg(target_os = "linux")]
    if let Some(bash) = super::shell()
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
    {
        let prefix = [
            bash.as_str(),
            "--posix",
            "--noprofile",
            "--norc",
            "-c",
            RAISE,
            "mercury-oom",
        ];
        return prefix
            .into_iter()
            .map(|part| T::from(part.to_owned()))
            .chain(argv)
            .collect();
    }
    argv
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use anyhow::{Context, Result};
    use std::process::{Command, Output};

    const SHELL: [&str; 4] = ["/bin/bash", "--noprofile", "--norc", "-c"];

    fn run(argv: &[String], environment: &[(&str, &str)]) -> Result<Output> {
        let (program, arguments) = argv.split_first().context("no program")?;
        Ok(Command::new(program)
            .args(arguments)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .envs(environment.iter().copied())
            .output()?)
    }

    fn command(script: &str) -> Vec<String> {
        SHELL
            .iter()
            .copied()
            .chain([script])
            .map(str::to_owned)
            .collect()
    }

    // These two do not depend on the score of the test process, which can already be 1000.
    #[test]
    fn the_prefix_writes_the_highest_score_before_the_command() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("score");
        let mut argv = first_to_end(command(&format!("cat '{}'", file.display())));
        for part in &mut argv {
            *part = part.replace("/proc/self/oom_score_adj", &file.display().to_string());
        }
        // The score file always exists, so `noclobber` from the caller must not stop the write.
        std::fs::write(&file, "0\n")?;
        let output = run(&argv, &[("SHELLOPTS", "braceexpand:noclobber:hashall")])?;
        assert_eq!(String::from_utf8(output.stdout)?, "1000\n");
        Ok(())
    }

    #[test]
    fn a_refused_write_still_runs_the_command_with_its_exit_status() -> Result<()> {
        let mut argv = first_to_end(command("echo ran; exit 7"));
        for part in &mut argv {
            *part = part.replace("/proc/self/oom_score_adj", "/proc/version");
        }
        let output = run(&argv, &[])?;
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(String::from_utf8(output.stdout)?, "ran\n");
        assert_eq!(String::from_utf8(output.stderr)?, "");
        Ok(())
    }

    #[test]
    fn the_command_sees_the_same_shell_and_environment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let startup = dir.path().join("startup");
        std::fs::write(&startup, "echo sourced >&2\n")?;
        let startup = startup.display().to_string();
        let probe = command(
            "env -0 | grep -zv '^_=' | sort -z; echo \"$0 $- $SHLVL\"; shopt -qo posix && echo posix; true",
        );
        let cases: [&[(&str, &str)]; 6] = [
            &[],
            &[("BASH_ENV", &startup)],
            &[("SHELLOPTS", "braceexpand:errexit:hashall")],
            &[("POSIXLY_CORRECT", "1")],
            &[("POSIXLY_CORRECT", "y")],
            &[
                ("BASH_FUNC_hello%%", "() { echo hi; }"),
                ("odd.name", "1"),
                ("CDPATH", "/tmp"),
            ],
        ];
        for environment in cases {
            let direct = run(&probe, environment)?;
            let prefixed = run(&first_to_end(probe.clone()), environment)?;
            assert_eq!(prefixed, direct, "{environment:?}");
        }
        Ok(())
    }
}
