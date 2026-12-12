use super::*;

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn repository() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("repo");
    fs::create_dir_all(root.join(".git")).unwrap();
    (directory, root)
}

#[test]
fn agents_files_chain_from_the_git_root_and_an_override_replaces_its_neighbor() {
    let (_directory, root) = repository();
    let workspace = root.join("packages/web");
    write(&root.join("AGENTS.md"), "repo rules");
    write(&root.join("packages/AGENTS.md"), "package rules");
    write(
        &root.join("packages/AGENTS.override.md"),
        "my package rules",
    );
    write(&workspace.join("AGENTS.md"), "web rules");
    write(&workspace.join("CLAUDE.md"), "lower priority");
    write(&root.join("other/AGENTS.md"), "a sibling folder");

    let context = load(&workspace).unwrap();
    let repo = context.find("repo rules").unwrap();
    let package = context.find("my package rules").unwrap();
    let web = context.find("web rules").unwrap();
    assert!(repo < package && package < web, "{context}");
    assert!(
        context.contains("## packages/AGENTS.override.md"),
        "{context}"
    );
    for absent in ["\npackage rules", "lower priority", "a sibling folder"] {
        assert!(!context.contains(absent), "{absent:?} leaked: {context}");
    }
}

#[test]
fn the_nearest_hermes_file_wins_over_every_other_kind() {
    let (_directory, root) = repository();
    let workspace = root.join("app");
    write(&root.join(".hermes.md"), "repo hermes");
    write(&workspace.join("HERMES.md"), "app hermes");
    write(&workspace.join("AGENTS.md"), "agents");
    let context = load(&workspace).unwrap();
    assert!(context.contains("app hermes"));
    assert!(!context.contains("repo hermes") && !context.contains("agents"));

    fs::remove_file(workspace.join("HERMES.md")).unwrap();
    let context = load(&workspace).unwrap();
    assert!(
        context.contains("## .hermes.md\n\nrepo hermes"),
        "{context}"
    );
}

#[test]
fn claude_then_cursor_files_apply_only_in_the_workspace() {
    let (_directory, root) = repository();
    let workspace = root.join("tool");
    write(&root.join("CLAUDE.md"), "parent claude");
    write(&workspace.join(".cursorrules"), "cursor rules");
    write(&workspace.join(".cursor/rules/b.mdc"), "rule b");
    write(&workspace.join(".cursor/rules/a.mdc"), "rule a");
    write(&workspace.join(".cursor/rules/notes.txt"), "not a rule");
    let context = load(&workspace).unwrap();
    assert!(!context.contains("parent claude"));
    let order: Vec<_> = ["cursor rules", "rule a", "rule b"]
        .iter()
        .map(|text| context.find(text).unwrap())
        .collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{context}");
    assert!(!context.contains("not a rule"));

    write(&workspace.join("CLAUDE.md"), "workspace claude");
    let context = load(&workspace).unwrap();
    assert!(context.contains("workspace claude") && !context.contains("cursor rules"));
}

#[test]
fn outside_a_repository_parent_folders_are_never_read() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("loose");
    write(&directory.path().join("AGENTS.md"), "planted in a parent");
    fs::create_dir_all(&workspace).unwrap();
    assert_eq!(load(&workspace), None);

    write(&workspace.join("AGENTS.md"), "local");
    assert!(load(&workspace).unwrap().contains("local"));
}

#[cfg(unix)]
#[test]
fn a_link_out_of_the_project_and_an_empty_file_are_ignored() {
    let (directory, root) = repository();
    let outside = directory.path().join("secret.md");
    write(&outside, "outside the project");
    fs::create_dir_all(&root).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("AGENTS.md")).unwrap();
    assert_eq!(load(&root), None);

    fs::remove_file(root.join("AGENTS.md")).unwrap();
    write(&root.join("AGENTS.md"), "  \n");
    assert_eq!(load(&root), None);
    assert_eq!(load(&directory.path().join("missing")), None);
}

#[test]
fn long_files_keep_their_start_and_end() {
    let text = format!("START{}END", "x".repeat(MAX_FILE_CHARS * 2));
    let kept = truncate(&text);
    assert!(kept.starts_with("START") && kept.ends_with("END"));
    assert!(kept.chars().count() < MAX_FILE_CHARS);
    let omitted = text.chars().count() - MAX_FILE_CHARS * 7 / 10 - MAX_FILE_CHARS / 5;
    assert!(
        kept.contains(&format!("[… {omitted} characters omitted …]")),
        "{}",
        &kept[..80]
    );
    let exact = "y".repeat(MAX_FILE_CHARS);
    assert_eq!(truncate(&exact), exact);
}

#[test]
fn many_cursor_rules_are_capped() {
    let directory = tempfile::tempdir().unwrap();
    for index in 0..MAX_CURSOR_RULES + 3 {
        write(
            &directory
                .path()
                .join(format!(".cursor/rules/{index:03}.mdc")),
            &format!("rule {index:03}"),
        );
    }
    let context = load(directory.path()).unwrap();
    assert!(context.contains(&format!("rule {:03}", MAX_CURSOR_RULES - 1)));
    assert!(!context.contains(&format!("rule {MAX_CURSOR_RULES:03}")));
}

#[test]
fn a_file_is_read_up_to_one_mebibyte() {
    let (_root, workspace) = repository();
    let path = workspace.join("AGENTS.md");
    write(&path, &format!("START{}END", "x".repeat(100_000)));
    let context = load(&workspace).unwrap();
    assert!(
        context.trim_end().ends_with("END"),
        "the whole file is read"
    );

    write(&path, &format!("START{}END", "x".repeat(2 * 1024 * 1024)));
    let context = load(&workspace).unwrap();
    assert!(!context.contains("END"), "reading stops at the cap");
    let omitted = 1024 * 1024 - MAX_FILE_CHARS * 7 / 10 - MAX_FILE_CHARS / 5;
    assert!(context.contains(&format!("[… {omitted} characters omitted …]")));
}

#[test]
fn a_subfolder_hint_arrives_once_on_the_first_call_that_reaches_it() {
    let (_directory, root) = repository();
    write(&root.join("AGENTS.md"), "repo rules");
    write(&root.join("backend/AGENTS.md"), "backend rules");
    write(&root.join("backend/AGENTS.override.md"), "my backend rules");
    write(&root.join("backend/src/main.rs"), "fn main() {}");
    write(&root.join("frontend/CLAUDE.md"), "frontend rules");
    write(&root.join("frontend/app.ts"), "");
    write(&root.join("node_modules/pkg/AGENTS.md"), "vendored rules");
    write(&root.join("node_modules/pkg/index.js"), "");
    let workspace = root.canonicalize().unwrap();
    let mut hinted = std::collections::HashSet::new();

    let first = hints(&workspace, r#"{"path":"backend/src/main.rs"}"#, &mut hinted).unwrap();
    assert!(
        first.contains("## backend/AGENTS.override.md\n\nmy backend rules"),
        "{first}"
    );
    for absent in ["\nbackend rules", "repo rules", "frontend"] {
        assert!(!first.contains(absent), "{absent:?} leaked: {first}");
    }
    assert_eq!(
        hints(&workspace, r#"{"path":"backend/src"}"#, &mut hinted),
        None
    );

    let other = hints(
        &workspace,
        r#"{"file_path":"frontend/app.ts","command":"ls"}"#,
        &mut hinted,
    )
    .unwrap();
    assert!(
        other.contains("## frontend/CLAUDE.md\n\nfrontend rules"),
        "{other}"
    );
    assert_eq!(
        hints(
            &workspace,
            r#"{"path":"node_modules/pkg/index.js"}"#,
            &mut hinted
        ),
        None
    );
}

#[test]
fn the_workspace_itself_and_paths_outside_it_bring_no_hint() {
    let (directory, root) = repository();
    write(&root.join("AGENTS.md"), "repo rules");
    write(&root.join("notes.md"), "");
    write(&directory.path().join("outside/AGENTS.md"), "outside rules");
    write(&directory.path().join("outside/file.md"), "");
    let workspace = root.canonicalize().unwrap();
    let mut hinted = std::collections::HashSet::new();

    for arguments in [
        r#"{"path":"notes.md"}"#,
        r#"{"path":"."}"#,
        r#"{"path":"../outside/file.md"}"#,
        r#"{"path":"missing/file.md"}"#,
        "not json",
    ] {
        assert_eq!(
            hints(&workspace, arguments, &mut hinted),
            None,
            "{arguments}"
        );
    }
}

#[test]
fn a_session_and_its_cloned_tools_share_the_folders_already_hinted() {
    let (_directory, root) = repository();
    write(&root.join("backend/AGENTS.md"), "backend rules");
    write(&root.join("backend/main.rs"), "");
    let tools = crate::tools::Context::new(&root).unwrap();
    let clone = tools.clone();

    let hint = tools
        .project_hints(r#"{"path":"backend/main.rs"}"#)
        .unwrap();
    assert!(
        hint.contains("## backend/AGENTS.md\n\nbackend rules"),
        "{hint}"
    );
    assert_eq!(clone.project_hints(r#"{"path":"backend"}"#), None);
}
