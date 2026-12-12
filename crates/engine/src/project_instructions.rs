//! Project instruction files for a conversation's workspace.
//!
//! They are read once, when the conversation pins its system prompt, so a
//! running conversation keeps a stable prompt. A new conversation, or a
//! context refresh, reads them again.
//!
//! One kind of file is used per conversation, first match wins:
//!
//! 1. `.hermes.md` or `HERMES.md`, the nearest one from the workspace up to the
//!    git root.
//! 2. `AGENTS.md`, every one from the git root down to the workspace, root
//!    first. An `AGENTS.override.md` replaces the `AGENTS.md` beside it.
//! 3. `CLAUDE.md` in the workspace.
//! 4. `.cursorrules` and `.cursor/rules/*.mdc` in the workspace.
//!
//! Outside a git repository only the workspace itself is read, so a file in a
//! parent folder never reaches an unrelated conversation. A file, or a link,
//! that resolves outside the project is ignored.
//!
//! Subfolders are discovered as the agent works in them, as Hermes does: the
//! first time a tool call names a path below the workspace, the nearest
//! instruction file between that path and the workspace is added to the tool's
//! result. The system prompt never changes, so the prompt cache is kept.
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// The most of one file that reaches the prompt.
const MAX_FILE_CHARS: usize = 20_000;
/// How much of an instruction file is read before truncation.
const MAX_READ_BYTES: u64 = 1024 * 1024;
const MAX_CURSOR_RULES: usize = 32;
/// The arguments that name a path the tool works on.
const PATH_ARGUMENTS: [&str; 3] = ["path", "file_path", "workdir"];
/// How many folders above a named path are checked for an instruction file.
const MAX_HINT_DEPTH: usize = 5;
/// Each folder's hint file, first match wins.
const HINT_FILES: [&str; 4] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "CLAUDE.md",
    ".cursorrules",
];
/// Folders that hold copies of other projects, never this project's instructions.
const SKIPPED_FOLDERS: [&str; 9] = [
    ".git",
    "node_modules",
    "target",
    "vendor",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
];

/// The project context section for `workspace`, if it has instruction files.
pub(crate) fn load(workspace: &Path) -> Option<String> {
    let workspace = workspace.canonicalize().ok()?;
    let git_root = workspace
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf);
    let project = git_root.clone().unwrap_or_else(|| workspace.clone());
    // Folders from the project root down to the workspace.
    let mut chain: Vec<PathBuf> = workspace
        .ancestors()
        .take_while(|dir| dir.starts_with(&project))
        .map(Path::to_path_buf)
        .collect();
    chain.reverse();

    let files = hermes(&chain)
        .or_else(|| agents(&chain))
        .or_else(|| existing(vec![workspace.join("CLAUDE.md")]))
        .or_else(|| existing(cursor(&workspace)))?;
    let sections: Vec<String> = files
        .iter()
        .filter_map(|path| {
            let text = read_inside(path, &project)?;
            let text = text.trim();
            // Labels use `/` on every platform so the prompt reads the same everywhere.
            let label = path
                .strip_prefix(&project)
                .unwrap_or(path)
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            (!text.is_empty()).then(|| format!("## {label}\n\n{}", truncate(text)))
        })
        .collect();
    (!sections.is_empty()).then(|| {
        format!(
            "# Project Context\n\nThese project instruction files apply to the workspace. Later files are more specific.\n\n{}",
            sections.join("\n\n")
        )
    })
}

/// Hint sections for the folders below `workspace` that a tool call's arguments name and
/// `hinted` has not seen yet. Every folder checked is remembered, with or without a file.
pub(crate) fn hints(
    workspace: &Path,
    arguments: &str,
    hinted: &mut std::collections::HashSet<PathBuf>,
) -> Option<String> {
    let arguments: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let mut sections = Vec::new();
    for raw in PATH_ARGUMENTS
        .iter()
        .filter_map(|key| arguments.get(key)?.as_str())
    {
        let Ok(path) = workspace.join(raw).canonicalize() else {
            continue;
        };
        let start = if path.is_dir() {
            path.as_path()
        } else {
            path.parent()?
        };
        for folder in start.ancestors().take(MAX_HINT_DEPTH) {
            if folder == workspace || !folder.starts_with(workspace) {
                break;
            }
            let skipped = folder.strip_prefix(workspace).is_ok_and(|inner| {
                inner
                    .iter()
                    .any(|part| SKIPPED_FOLDERS.iter().any(|name| part == *name))
            });
            if skipped || !hinted.insert(folder.to_path_buf()) {
                continue;
            }
            let found = HINT_FILES
                .iter()
                .map(|name| folder.join(name))
                .find(|file| file.is_file());
            if let Some(file) = found
                && let Some(text) =
                    read_inside(&file, workspace).filter(|text| !text.trim().is_empty())
            {
                let label = file
                    .strip_prefix(workspace)
                    .unwrap_or(&file)
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                sections.push(format!("## {label}\n\n{}", truncate(text.trim())));
            }
        }
    }
    (!sections.is_empty()).then(|| {
        format!(
            "\n\n[Project instructions for the folders this call reached. They are more specific than the workspace's.]\n\n{}",
            sections.join("\n\n")
        )
    })
}

fn hermes(chain: &[PathBuf]) -> Option<Vec<PathBuf>> {
    chain.iter().rev().find_map(|dir| {
        [".hermes.md", "HERMES.md"]
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
            .map(|path| vec![path])
    })
}

fn agents(chain: &[PathBuf]) -> Option<Vec<PathBuf>> {
    existing(
        chain
            .iter()
            .map(|dir| {
                let personal = dir.join("AGENTS.override.md");
                if personal.is_file() {
                    personal
                } else {
                    dir.join("AGENTS.md")
                }
            })
            .collect(),
    )
}

fn cursor(workspace: &Path) -> Vec<PathBuf> {
    let mut files = vec![workspace.join(".cursorrules")];
    if let Ok(entries) = fs::read_dir(workspace.join(".cursor/rules")) {
        let mut rules: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "mdc"))
            .collect();
        rules.sort();
        rules.truncate(MAX_CURSOR_RULES);
        files.extend(rules);
    }
    files
}

fn existing(paths: Vec<PathBuf>) -> Option<Vec<PathBuf>> {
    let files: Vec<PathBuf> = paths.into_iter().filter(|path| path.is_file()).collect();
    (!files.is_empty()).then_some(files)
}

/// The file's text when it resolves inside `project`.
fn read_inside(path: &Path, project: &Path) -> Option<String> {
    let resolved = path.canonicalize().ok()?;
    if !resolved.starts_with(project) {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(&resolved)
        .ok()?
        .take(MAX_READ_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Keeps 70% from the start and 20% from the end of a long file.
fn truncate(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_FILE_CHARS {
        return text.to_owned();
    }
    let head: String = text.chars().take(MAX_FILE_CHARS * 7 / 10).collect();
    let tail: String = text.chars().skip(count - MAX_FILE_CHARS / 5).collect();
    format!(
        "{head}\n\n[… {} characters omitted …]\n\n{tail}",
        count - head.chars().count() - tail.chars().count()
    )
}

#[cfg(test)]
mod tests;
