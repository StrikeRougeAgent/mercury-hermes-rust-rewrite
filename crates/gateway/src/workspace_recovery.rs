//! Workspace recovery through the attached session's private authority.
use super::*;
use hermes_engine::{checkpoint::Store, settings::ProfileSettings};

enum Request {
    List,
    Diff(String),
    SessionDiff,
    Restore {
        id: String,
        confirmation: Option<String>,
        confirmed: bool,
    },
}

impl Request {
    fn read(method: &str, params: &Value) -> Result<Self, RpcError> {
        let hash = || required_string(params, "hash").map(str::to_owned);
        match method {
            "rollback.list" => Ok(Self::List),
            "rollback.diff" => Ok(Self::Diff(hash()?)),
            "rollback.session_diff" => Ok(Self::SessionDiff),
            "rollback.restore" => {
                if !params["file_path"].is_null() {
                    return Err(RpcError::invalid(
                        "Review and restore the checkpoint as a whole",
                    ));
                }
                Ok(Self::Restore {
                    id: hash()?,
                    confirmation: optional_string(params, "confirmation")?.map(str::to_owned),
                    confirmed: params["confirm"] == true,
                })
            }
            _ => Err(RpcError::unsupported(
                "Unknown workspace recovery operation",
            )),
        }
    }

    fn confirmation(&self) -> Result<&str, RpcError> {
        match self {
            Self::Restore {
                confirmation: Some(proof),
                confirmed: true,
                ..
            } => Ok(proof),
            _ => Err(RpcError::invalid(
                "Review this checkpoint and confirm the proposed restore",
            )),
        }
    }
}

fn refused(error: anyhow::Error) -> RpcError {
    RpcError::new(4001, "checkpoint_unavailable", format!("{error:#}"))
}

impl Shared {
    pub(super) async fn workspace_recovery(
        self: &Arc<Self>,
        method: &str,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let request = Request::read(method, params)?;
        let session = self.attached(params, peer).await?;
        if matches!(request, Request::Restore { .. }) {
            require_recovery_owner(peer)?;
            let shared = self.clone();
            // The owner waits for a restore that started, even if the calling socket leaves.
            return self
                .gateway_tasks
                .spawn(async move {
                    let _catalog = shared.catalog_edits.lock().await;
                    let owner = shared.clone();
                    tokio::task::spawn_blocking(move || owner.restore_workspace(&session, request))
                        .await
                        .map_err(RpcError::internal)?
                })
                .await
                .map_err(RpcError::internal)?;
        }
        let root = self.library.root().to_path_buf();
        let private = peer.local_native;
        tokio::task::spawn_blocking(move || read_or_apply(&root, &session, request, private))
            .await
            .map_err(RpcError::internal)?
    }

    fn restore_workspace(&self, session: &LiveSession, request: Request) -> RpcResult {
        let admissions = lock(&self.admissions);
        let view = lock(&session.view);
        if self.shutdown.is_cancelled() {
            return Err(RpcError::fenced(
                "shutdown",
                "Gateway is shutting down",
                &view,
            ));
        }
        let busy = || {
            RpcError::fenced(
                "session_busy",
                "Finish or cancel outstanding work before restoring files",
                &view,
            )
        };
        if view.running
            || session.processes.has_running_jobs()
            || session.delegations.has_running_jobs()
            || view
                .authority
                .receipts
                .iter()
                .any(|receipt| receipt.status != "terminal")
        {
            return Err(busy());
        }
        let _engine = session.engine.try_lock().map_err(|_| busy())?;
        drop(view);
        drop(admissions);
        read_or_apply(self.library.root(), session, request, true)
    }
}

fn read_or_apply(root: &Path, session: &LiveSession, request: Request, private: bool) -> RpcResult {
    let configured = ProfileSettings::load(root).map_err(RpcError::internal)?;
    if !configured.checkpoints_enabled {
        if matches!(request, Request::SessionDiff) {
            return Ok(json!({"enabled":false,"success":false,"stat":"","diff":"","diff_lines":0,"empty":false,"error":null}));
        }
        return Ok(
            json!({"enabled":false,"checkpoints":[],"success":false,"reason":"Checkpoints are off for this profile"}),
        );
    }
    let (session_id, workspace, terminal) = {
        let summary = lock(&session.summary);
        let settings = lock(&session.settings);
        (
            summary.id.clone(),
            settings.cwd.clone(),
            private && operator_conversation(&summary, &settings),
        )
    };
    if matches!(request, Request::Restore { .. }) && !terminal {
        return Err(RpcError::new(
            4403,
            "permission_denied",
            "Workspace restoration needs a private owned native conversation",
        ));
    }
    let workspace = workspace
        .context("This conversation has no workspace")
        .map_err(refused)?
        .canonicalize()
        .context("The session workspace is unavailable")
        .map_err(refused)?;
    let store =
        Store::open(root, configured.checkpoint_max_snapshots).map_err(RpcError::internal)?;

    if matches!(request, Request::SessionDiff) {
        return session_diff(&store, &workspace);
    }
    if matches!(request, Request::List) {
        let mut rows = file_rows(&store, &workspace)?;
        if terminal {
            rows.extend(store.terminal_list(&workspace, &session_id).map_err(refused)?.into_iter().map(|group| {
                json!({
                    "hash":group.id,"timestamp":group.created_at,"message":"Before terminal command",
                    "paths":group.paths,"state":group.state,"turn_index":group.turn_index,
                    "tool_call_id":group.tool_call_id
                })
            }));
        }
        rows.sort_by(|a, b| b["timestamp"].as_str().cmp(&a["timestamp"].as_str()));
        return Ok(json!({"enabled":true,"checkpoints":rows}));
    }
    let checkpoint = match &request {
        Request::Diff(id) | Request::Restore { id, .. } => id,
        Request::List | Request::SessionDiff => unreachable!(),
    };
    if checkpoint.starts_with("terminal-") {
        if !terminal {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "Terminal checkpoints need their private native conversation",
            ));
        }
        return match &request {
            Request::Diff(id) => {
                let plan = store
                    .prepare_terminal_restore(&workspace, &session_id, id)
                    .map_err(refused)?;
                Ok(
                    json!({"diff":plan.preview,"confirmation":plan.confirmation,"checkpoint":plan.summary}),
                )
            }
            Request::Restore { id, .. } => {
                let result = store
                    .restore_terminal(&workspace, &session_id, id, request.confirmation()?)
                    .map_err(refused)?;
                Ok(json!({
                    "success":result.error.is_none(),"restored_to":id,"restored_files":result.restored_files,
                    "undo_checkpoint_id":result.undo_checkpoint_id,"error":result.error
                }))
            }
            Request::List | Request::SessionDiff => unreachable!(),
        };
    }
    if !store
        .list()
        .map_err(refused)?
        .iter()
        .any(|row| row.workspace == workspace && &row.id == checkpoint)
    {
        return Err(RpcError::new(
            4004,
            "checkpoint_not_found",
            "No such checkpoint in this conversation",
        ));
    }
    let plan = store.prepare_restore(checkpoint).map_err(refused)?;
    match request {
        Request::Diff(_) => Ok(
            json!({"stat":plan.description,"diff":plan.preview,"confirmation":plan.confirmation()}),
        ),
        Request::Restore { .. } => {
            if request.confirmation()? != plan.confirmation() {
                return Err(RpcError::new(
                    4001,
                    "checkpoint_changed",
                    "Checkpoint changed after review",
                ));
            }
            let restored = store.restore(&plan, true).map_err(refused)?;
            Ok(
                json!({"success":true,"restored_to":restored.id,"file":restored.path,"restored_files":[restored.path]}),
            )
        }
        Request::List | Request::SessionDiff => unreachable!(),
    }
}

/// Upstream `rollback.session_diff`: everything changed since the
/// session's earliest retained checkpoint, as data. Mercury checkpoints
/// are per-file write records rather than whole-tree snapshots, so the
/// subset diffs the earliest retained checkpoint's file against its
/// current contents (changed lines only, no context). Pure read: the
/// store and the working tree are never mutated. `diff_lines` counts
/// the whole body; `diff` is cut at whole lines to fit the same 4 MiB
/// frame upstream bounds (`_SESSION_DIFF_BYTES`).
fn session_diff(store: &Store, workspace: &Path) -> RpcResult {
    let empty = json!({"enabled":true,"success":true,"stat":"","diff":"","diff_lines":0,"empty":true,"error":null});
    // `earliest` reads the current file through the checkpoint store's
    // workspace-confined, bounded reader, so a symbolic link escaping the
    // workspace surfaces as `checkpoint_unavailable` instead of leaking
    // the outside file's contents to a scoped Read client.
    let Some((path, before, current)) = store.earliest(workspace).map_err(refused)? else {
        return Ok(empty);
    };
    let (changes, insertions, deletions) =
        line_diff(before.as_deref().unwrap_or_default(), current.as_deref().unwrap_or_default());
    if insertions + deletions == 0 {
        return Ok(empty);
    }
    let mut lines = vec![
        format!("--- a/{}", path.display()),
        format!("+++ b/{}", path.display()),
    ];
    lines.extend(changes);
    let diff_lines = lines.len();
    let mut body = String::new();
    for line in &lines {
        if body.len() + line.len() + 1 > 4 * 1024 * 1024 {
            break;
        }
        body.push_str(line);
        body.push('\n');
    }
    let stat = format!(
        "{} | {} insertions(+), {} deletions(-)",
        path.display(),
        insertions,
        deletions
    );
    Ok(json!({"enabled":true,"success":true,"stat":stat,"diff":body.trim_end_matches('\n'),"diff_lines":diff_lines,"empty":false,"error":null}))
}

/// Changed lines only: `-` lines from `before`, `+` lines from
/// `current`, via a bounded LCS walk (deletions-then-insertions
/// fallback for very large files).
fn line_diff(before: &str, current: &str) -> (Vec<String>, usize, usize) {
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = current.lines().collect();
    let mut changes = Vec::new();
    let (mut insertions, mut deletions) = (0, 0);
    if old.len().saturating_mul(new.len()) > 1_000_000 {
        for line in &old {
            changes.push(format!("-{line}"));
            deletions += 1;
        }
        for line in &new {
            changes.push(format!("+{line}"));
            insertions += 1;
        }
        return (changes, insertions, deletions);
    }
    let (rows, cols) = (old.len(), new.len());
    let mut table = vec![vec![0u32; cols + 1]; rows + 1];
    for i in (0..rows).rev() {
        for j in (0..cols).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < rows && j < cols {
        if old[i] == new[j] {
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            changes.push(format!("-{}", old[i]));
            deletions += 1;
            i += 1;
        } else {
            changes.push(format!("+{}", new[j]));
            insertions += 1;
            j += 1;
        }
    }
    while i < rows {
        changes.push(format!("-{}", old[i]));
        deletions += 1;
        i += 1;
    }
    while j < cols {
        changes.push(format!("+{}", new[j]));
        insertions += 1;
        j += 1;
    }
    (changes, insertions, deletions)
}

fn file_rows(store: &Store, workspace: &Path) -> Result<Vec<Value>, RpcError> {
    Ok(store
        .list()
        .map_err(refused)?
        .into_iter()
        .filter(|row| row.workspace == workspace)
        .map(|row| json!({"hash":row.id,"timestamp":row.created_at,"message":row.label}))
        .collect())
}
