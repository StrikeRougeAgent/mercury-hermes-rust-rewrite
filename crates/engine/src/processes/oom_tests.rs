//! Linux: the commands that the terminal tool starts are the first that the kernel ends in a full memory cgroup.
#![cfg(target_os = "linux")]
use super::{Registry, tests::call};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

// A child of the command's shell reads its own score, so inheritance is checked too.
const SCORE: &str = "sh -c 'cat /proc/self/oom_score_adj'";

/// A score test proves nothing in a process that already has the highest score, because a command
/// inherits it. A process that raised its score without privilege can lower it again.
pub(crate) fn lower_own_score() -> Result<()> {
    let written = std::fs::write("/proc/self/oom_score_adj", "0");
    let score: i32 = std::fs::read_to_string("/proc/self/oom_score_adj")?
        .trim()
        .parse()?;
    ensure!(
        score < 1000,
        "cannot prove the score here: this process has {score} ({written:?})"
    );
    Ok(())
}

/// For the PTY test, which is at its complexity ceiling: the file holds the score its command read.
pub(crate) fn assert_highest_score(proof: &std::path::Path) {
    let score = std::fs::read_to_string(proof).unwrap();
    assert_eq!(score, "1000\n", "PTY command score");
}

fn output(result: &Value) -> Result<&str> {
    result["output"].as_str().context("no output")
}

#[tokio::test]
async fn a_terminal_command_starts_with_the_highest_oom_score() -> Result<()> {
    lower_own_score()?;
    let workspace = tempfile::tempdir()?;
    let mut registry = Registry::new(workspace.path(), workspace.path());
    let first = call(&mut registry, "terminal", json!({"command": SCORE})).await?;
    assert_eq!(output(&first)?, "1000\n", "{first}");
    // The next command starts from the saved shell state of the first one.
    let second = call(&mut registry, "terminal", json!({"command": SCORE})).await?;
    assert_eq!(output(&second)?, "1000\n", "{second}");
    Ok(())
}

#[tokio::test]
async fn a_background_command_starts_with_the_highest_oom_score() -> Result<()> {
    lower_own_score()?;
    let workspace = tempfile::tempdir()?;
    let mut registry = Registry::new(workspace.path(), workspace.path());
    let started = call(
        &mut registry,
        "terminal",
        json!({"command": SCORE, "background": true}),
    )
    .await?;
    let id = started["session_id"].as_str().context("no session")?;
    let done = call(
        &mut registry,
        "process_manage",
        json!({"action": "wait", "session_id": id, "timeout": 30}),
    )
    .await?;
    assert_eq!(output(&done)?, "1000\n", "{done}");
    Ok(())
}
