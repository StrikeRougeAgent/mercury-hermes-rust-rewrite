//! Hermetic tests for plugin source provenance, dependency approval, and revocation.
//! All repositories are local temporary Git repositories and all URLs are inert example.test
//! identities. No provider or network is contacted.

mod skill_lifecycle_tests;

use super::*;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git is installed");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn local_repository(base: &Path, package: &str, body: &str) -> (PathBuf, String, String) {
    let repo = base.join("repo");
    fs::create_dir_all(repo.join(package)).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "Mercury fixture"]);
    git(&repo, &["config", "user.email", "fixture@example.test"]);
    fs::write(
        repo.join(package).join("plugin.yaml"),
        "name: tiny\nversion: 1.0.0\n",
    )
    .unwrap();
    fs::write(repo.join(package).join("__init__.py"), body).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "fixture A"]);
    let a = git(&repo, &["rev-parse", "HEAD"]);
    fs::write(
        repo.join(package).join("__init__.py"),
        "def register(ctx):\n    pass\n# commit B\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "fixture B"]);
    let b = git(&repo, &["rev-parse", "HEAD"]);
    (repo, a, b)
}

fn entry(commit: &str, subdir: &str) -> CatalogEntry {
    CatalogEntry {
        name: "tiny".into(),
        title: "Tiny fixture".into(),
        repo: "https://example.test/owner/repo".into(),
        sha: commit.into(),
        subdir: subdir.into(),
    }
}

fn policy(root: &Path, value: &Value) {
    fs::create_dir_all(root.join("plugins")).unwrap();
    fs::write(
        root.join("plugins/policy.json"),
        serde_json::to_vec_pretty(value).unwrap(),
    )
    .unwrap();
}

fn repo_approval(source: &PluginSource, requirements: &[&str]) -> Value {
    json!({
        "dependency_approvals": [{
            "name": "tiny",
            "source": {"repository": source.repository, "commit": source.commit, "subdir": source.subdir},
            "requirements": requirements,
        }],
        "revocations": []
    })
}

fn checkout(repo: &Path, commit: &str, base: &Path) -> PathBuf {
    let staging = base.join("checkout");
    fs::create_dir_all(&staging).unwrap();
    checkout_pinned(&staging, repo.to_str().unwrap(), commit).unwrap();
    staging
}

fn child_names(path: &Path) -> Vec<OsString> {
    let mut names = fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn local_git_checkout_uses_the_exact_pin_and_records_that_source() {
    let fixture = tempfile::tempdir().unwrap();
    let (repo, a, b) = local_repository(
        fixture.path(),
        "plugin",
        "def register(ctx):\n    pass\n# commit A\n",
    );
    assert_ne!(a, b);
    let checkout = checkout(&repo, &a, &fixture.path().join("pin"));
    assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), a);
    assert_eq!(
        fs::read_to_string(checkout.join("plugin/__init__.py"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["def register(ctx):", "    pass", "# commit A"]
    );

    let profile = fixture.path().join("profile");
    fs::create_dir_all(profile.join("plugins")).unwrap();
    let installed = install_checkout(
        &profile,
        &entry(&a, "plugin"),
        &checkout.join("plugin"),
        None,
        |_, _| panic!("a dependency-free fixture must not invoke dependency installation"),
    )
    .unwrap();
    assert_eq!(installed.sha, a);
    assert_eq!(
        installed.provenance.as_ref().unwrap().source,
        PluginSource::from_catalog(&entry(&a, "plugin")).unwrap()
    );
    assert_eq!(
        provenance_status(&profile, &installed).state,
        ProvenanceState::Trusted
    );

    // The repository's later commit and a same-name local edit cannot change the installed tree.
    fs::write(checkout.join("plugin/__init__.py"), "diverged\n").unwrap();
    assert_eq!(
        fs::read_to_string(profile.join("plugins/tiny/__init__.py"))
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        ["def register(ctx):", "    pass", "# commit A"]
    );
}

#[test]
fn unapproved_dependency_update_is_refused_before_installer_and_keeps_old_runtime_files() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    fs::create_dir_all(root.join("plugins")).unwrap();
    let old_source = fixture.path().join("old");
    fs::create_dir_all(&old_source).unwrap();
    fs::write(
        old_source.join("plugin.yaml"),
        "name: tiny\nversion: 1.0.0\n",
    )
    .unwrap();
    fs::write(old_source.join("__init__.py"), "OLD_MARKER = 'old'\n").unwrap();
    let old_entry = entry(&"1".repeat(40), "");
    let old = install_checkout(&root, &old_entry, &old_source, None, |_, _| {
        panic!("no requirements")
    })
    .unwrap();
    let before_index = fs::read(root.join("plugins/installed.json")).unwrap();
    let before_tree = fs::read(root.join("plugins/tiny/__init__.py")).unwrap();
    let generation_dir = root.join("plugin-data/tiny");
    let before_generations = child_names(&generation_dir);
    assert!(
        !before_generations.is_empty(),
        "the old Python package generation is part of the rollback state"
    );

    let update = fixture.path().join("update");
    fs::create_dir_all(&update).unwrap();
    fs::write(
        update.join("plugin.yaml"),
        "name: tiny\nversion: 2.0.0\npython_dependencies: [tiny==1.0]\n",
    )
    .unwrap();
    fs::write(update.join("__init__.py"), "NEW_MARKER = 'new'\n").unwrap();
    let mut installer_called = false;
    let result = install_checkout(&root, &entry(&"2".repeat(40), ""), &update, None, |_, _| {
        installer_called = true;
        Ok(())
    });
    assert!(result.is_err());
    assert!(
        !installer_called,
        "refusal must precede package staging/install action"
    );
    assert_eq!(
        fs::read(root.join("plugins/installed.json")).unwrap(),
        before_index
    );
    assert_eq!(
        fs::read(root.join("plugins/tiny/__init__.py")).unwrap(),
        before_tree
    );
    assert_eq!(installed(&root).unwrap(), vec![old]);
    assert_eq!(
        child_names(&generation_dir),
        before_generations,
        "rejection leaves the previously published package generation untouched"
    );
}

#[test]
fn dependency_policy_is_rechecked_after_staging_before_update_publication() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    fs::create_dir_all(root.join("plugins")).unwrap();
    let source = fixture.path().join("source");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("plugin.yaml"),
        "name: tiny\npython_dependencies: [tiny==1.0]\n",
    )
    .unwrap();
    fs::write(source.join("__init__.py"), "VALUE = 'candidate'\n").unwrap();
    let catalog = entry(&"3".repeat(40), "");
    let identity = PluginSource::from_catalog(&catalog).unwrap();
    policy(&root, &repo_approval(&identity, &["tiny==1.0"]));

    let (staged_tx, staged_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let root_thread = root.clone();
    let source_thread = source.clone();
    let result = std::thread::spawn(move || {
        install_checkout(&root_thread, &catalog, &source_thread, None, |stage, _| {
            fs::write(stage.join("fixture.marker"), "staged")?;
            staged_tx.send(()).unwrap();
            resume_rx.recv().unwrap();
            Ok(())
        })
    });
    staged_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .unwrap();
    policy(
        &root,
        &json!({"dependency_approvals": [], "revocations": []}),
    );
    resume_tx.send(()).unwrap();
    assert!(
        result.join().unwrap().is_err(),
        "the staged approval must be checked again at publication"
    );
    assert!(installed(&root).unwrap().is_empty());
    assert!(!root.join("plugins/tiny").exists());
    assert_eq!(
        fs::read_dir(root.join("plugin-data/tiny/python-package-generations"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn missing_evidence_and_changed_files_are_review_states_and_plugin_revocation_wins() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let legacy = Installed {
        name: "tiny".into(),
        enabled: true,
        ..Default::default()
    };
    save(root, std::slice::from_ref(&legacy)).unwrap();
    assert_eq!(
        provenance_status(root, &legacy).state,
        ProvenanceState::NeedsReview
    );
    policy(
        root,
        &json!({"dependency_approvals": [], "revocations": [{"kind":"plugin", "name":"tiny"}]}),
    );
    assert_eq!(
        provenance_status(root, &legacy).state,
        ProvenanceState::Revoked
    );
    assert!(
        set_enabled(root, "tiny", true).is_err(),
        "a revoked legacy record cannot be enabled"
    );

    policy(
        root,
        &json!({"dependency_approvals": [], "revocations": []}),
    );
    let source = fixture.path().join("reviewed");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("plugin.json"),
        r#"{"name":"tiny","version":"0.1.0"}"#,
    )
    .unwrap();
    let reviewed = install_checkout(root, &entry(&"4".repeat(40), ""), &source, None, |_, _| {
        panic!("no requirements")
    })
    .unwrap();
    assert_eq!(
        provenance_status(root, &reviewed).state,
        ProvenanceState::Trusted
    );
    fs::write(
        root.join("plugins/tiny/plugin.json"),
        r#"{"name":"tiny","version":"locally edited"}"#,
    )
    .unwrap();
    assert_eq!(
        provenance_status(root, &reviewed).state,
        ProvenanceState::Drift
    );
    assert!(set_enabled(root, "tiny", true).is_err());

    fs::write(root.join("plugins/policy.json"), "{").unwrap();
    assert_eq!(
        provenance_status(root, &reviewed).state,
        ProvenanceState::PolicyError
    );
}

#[test]
fn updating_a_disabled_plugin_preserves_its_preferences_and_failed_publication_restores_it() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    let source = fixture.path().join("source");
    let skill = source.join("skills/example");
    fs::create_dir_all(&skill).unwrap();
    const SKILL: &str = "plugin/tiny/example";
    let update = |commit: &str, text: &str| {
        fs::write(source.join("plugin.json"), r#"{"name":"tiny"}"#).unwrap();
        fs::write(skill.join("SKILL.md"), text).unwrap();
        install_checkout(&root, &entry(&commit.repeat(40), ""), &source, None, |_, _| {
            panic!("no requirements")
        })
    };
    update("a", "first document").unwrap();
    crate::skill_catalog::enable(&root, SKILL, false).unwrap();
    assert!(update("d", "still optional").unwrap().enabled);
    assert!(crate::skill_catalog::status(&root).unwrap().disabled.contains(SKILL));
    set_enabled(&root, "tiny", false).unwrap();
    let kept = update("b", "updated document").unwrap();
    assert!(!kept.enabled);
    let store_path = root.join("desktop-skills.json");
    let store = fs::read(&store_path).unwrap();
    let preferences: Value = serde_json::from_slice(&store).unwrap();
    assert_eq!(preferences["disabled"], json!([SKILL]));

    let lock = root.join("desktop-skills.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(update("c", "rejected document").is_err());
    assert_eq!(installed(&root).unwrap(), vec![kept.clone()]);
    assert_eq!(
        provenance_status(&root, &kept).state,
        ProvenanceState::Trusted
    );
    assert_eq!(fs::read(store_path).unwrap(), store);
    assert_eq!(
        fs::read_to_string(root.join("plugins/tiny/skills/example/SKILL.md")).unwrap(),
        "updated document"
    );

    // An explicit re-enable has the same effect as the plugin switch.
    fs::remove_dir(lock).unwrap();
    let reactivated = install_checkout_with_enabled(
        &root, &entry(&"e".repeat(40), ""), &source, None, Some(true), |_, _| unreachable!(),
    ).unwrap();
    assert!(reactivated.enabled);
    let catalog = crate::skill_catalog::status(&root).unwrap();
    assert!(catalog.installed.contains(SKILL));
    assert!(!catalog.disabled.contains(SKILL));
}

#[tokio::test]
async fn revocation_blocks_resident_python_handle_and_does_not_restart_registration() {
    if python_host().is_none() {
        eprintln!("skipping embedded Python provenance test: build mercury-python-host first");
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    fs::create_dir_all(root.join("plugins")).unwrap();
    let package = fixture.path().join("plugin-source");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("plugin.yaml"), "name: tiny\nversion: 1.0.0\n").unwrap();
    fs::write(
        package.join("__init__.py"),
        r#"
import os
from pathlib import Path
def register(ctx):
    marker = Path(os.environ["PLUGIN_DATA"]) / "registration-count"
    count = int(marker.read_text()) if marker.exists() else 0
    marker.write_text(str(count + 1))
    ctx.register_command("hello", lambda raw: "hello")
"#,
    )
    .unwrap();
    let marker = root.join("plugin-data/tiny/registration-count");
    let record = install_checkout(&root, &entry(&"5".repeat(40), ""), &package, None, |_, _| {
        panic!("no requirements")
    })
    .unwrap();
    assert_eq!(
        record.provenance.as_ref().unwrap().python_requirements,
        Vec::<String>::new()
    );
    let runtime = PluginRuntime::new(root.clone(), None);
    let statuses = runtime.inventory().await;
    let status = statuses.iter().find(|status| status.id == "tiny").unwrap();
    assert!(status.issue.is_none(), "{:?}", status.issue);
    let handle = status.handle.clone().unwrap();
    assert_eq!(fs::read_to_string(&marker).unwrap(), "1");
    let command = json!({"name":"hello", "arguments":""});
    assert_eq!(
        handle
            .request("hermes/command", command.clone())
            .await
            .unwrap(),
        "hello"
    );

    let packages = python_packages::selected(
        &root.join("plugin-data/tiny"),
        record.python_package_generation.as_deref(),
    )
    .unwrap();
    let changed = packages.join("local-edit.txt");
    fs::write(&changed, "local package change").unwrap();
    assert!(
        handle
            .request("hermes/command", command.clone())
            .await
            .is_err()
    );
    fs::remove_file(changed).unwrap();

    policy(
        &root,
        &json!({"dependency_approvals": [], "revocations": [{"kind":"plugin", "name":"tiny"}]}),
    );
    assert!(handle.request("hermes/command", command).await.is_err());
    assert!(set_enabled(&root, "tiny", true).is_err());
    let after = runtime.inventory().await;
    assert!(
        after
            .iter()
            .find(|status| status.id == "tiny")
            .unwrap()
            .handle
            .is_none()
    );
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        "1",
        "revocation cannot trigger another worker startup"
    );
    runtime.close().await.unwrap();
}

#[test]
fn ids_with_underscores_install_apart_from_their_hyphenated_twin() {
    let fixture = tempfile::tempdir().unwrap();
    let profile = fixture.path().join("profile");
    fs::create_dir_all(profile.join("plugins")).unwrap();
    let mut records = vec![];
    for name in ["hermes_otel", "hermes-otel"] {
        let source = fixture.path().join(format!("source-{name}"));
        fs::create_dir_all(&source).unwrap();
        fs::write(
            source.join("plugin.json"),
            json!({"name": name, "version": "1.0.0"}).to_string(),
        )
        .unwrap();
        let catalog = CatalogEntry { name: name.into(), ..entry(&"6".repeat(40), "") };
        records.push(install_checkout(&profile, &catalog, &source, None, |_, _| unreachable!()).unwrap());
    }
    let names: Vec<_> = installed(&profile).unwrap().into_iter().map(|plugin| plugin.name).collect();
    assert_eq!(names, ["hermes_otel", "hermes-otel"]);
    assert!(profile.join("plugins/hermes_otel/plugin.json").is_file());
    assert!(profile.join("plugins/hermes-otel/plugin.json").is_file());
    for record in &records {
        assert_eq!(provenance_status(&profile, record).state, ProvenanceState::Trusted, "{}", record.name);
    }

}

#[test]
fn a_profile_replaced_while_dependencies_download_never_receives_the_install() {
    let temp = tempfile::tempdir().unwrap();
    let profile = super::profile_tests::NamedProfile::open(temp.path());
    let home = temp.path().join("profiles/work");
    let source = temp.path().join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("plugin.yaml"), "name: tiny\npython_dependencies: [tiny==1.0]\n").unwrap();
    fs::write(source.join("__init__.py"), "").unwrap();
    let pin = entry(&"9".repeat(40), "");
    let identity = PluginSource::from_catalog(&pin).unwrap();
    policy(&home, &repo_approval(&identity, &["tiny==1.0"]));
    let error = install_checkout(&profile, &pin, &source, None, |stage, _| {
        assert!(!stage.starts_with(&home));
        profile.replace();
        fs::write(stage.join("marker"), "download complete")?;
        Ok(())
    }).unwrap_err();
    assert!(format!("{error:#}").contains("created again"), "{error:#}");
    assert!(!home.join("plugins/tiny").exists());
    assert!(!home.join("plugins/installed.json").exists());
    assert!(!home.join("plugin-data").exists());
}
