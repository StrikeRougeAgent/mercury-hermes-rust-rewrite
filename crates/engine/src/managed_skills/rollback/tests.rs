use super::*;

fn skill_md(body: &str) -> String {
    format!("---\nname: deploy\ndescription: Check a deploy\n---\n{body}\n")
}

fn put(path: &str, content: &str) -> FileEdit {
    FileEdit::Put {
        path: path.into(),
        content: content.into(),
    }
}

fn approve(store: &Store, operation: Operation) -> u64 {
    let review = store.propose(vec![operation]).unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    store.read_snapshot("deploy").unwrap().skill.revision
}

fn edit(revision: u64, files: Vec<FileEdit>) -> Operation {
    Operation {
        name: "deploy".into(),
        action: SkillAction::Edit,
        expected_revision: Some(revision),
        files,
    }
}

#[test]
fn a_rollback_is_reviewed_and_restores_the_earlier_files_after_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve(
        &store,
        Operation {
            name: "deploy".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![put("SKILL.md", &skill_md("Build, then ship."))],
        },
    );
    let second = approve(
        &store,
        edit(
            first,
            vec![
                put("SKILL.md", &skill_md("Build, test, then ship.")),
                put("references/tests.md", "Run every suite."),
            ],
        ),
    );
    // A protected skill takes no rollback. Protecting and unprotecting change the revision but
    // not the files.
    let protected = store
        .set_protected("deploy", second, true)
        .unwrap()
        .revision;
    assert!(
        store
            .propose_rollback("deploy", first)
            .unwrap_err()
            .to_string()
            .contains("protected")
    );
    let protected = store
        .set_protected("deploy", protected, false)
        .unwrap()
        .revision;

    let store = Store::new(directory.path());
    let review = store.propose_rollback("deploy", first).unwrap();
    assert_eq!(
        store.read_snapshot("deploy").unwrap().skill.revision,
        protected,
        "nothing changes before the review is approved"
    );
    store.resolve(&review.id, &review.revision, true).unwrap();

    let rolled_back = Store::new(directory.path())
        .read_snapshot("deploy")
        .unwrap();
    assert_eq!(
        rolled_back.files,
        BTreeMap::from([("SKILL.md".into(), skill_md("Build, then ship."))])
    );
    assert!(rolled_back.skill.revision > protected);

    // The unprotect revision holds the second revision's files, so it can be returned to as well.
    let forward = store.propose_rollback("deploy", protected).unwrap();
    store.resolve(&forward.id, &forward.revision, true).unwrap();
    assert_eq!(
        store.read_snapshot("deploy").unwrap().files["references/tests.md"],
        "Run every suite."
    );
}

#[test]
fn a_rollback_needs_an_earlier_kept_revision_and_a_current_skill() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve(
        &store,
        Operation {
            name: "deploy".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![put("SKILL.md", &skill_md("Build, then ship."))],
        },
    );
    let error = |result: Result<ReviewSummary>| result.unwrap_err().to_string();
    assert!(error(store.propose_rollback("deploy", first)).contains("before its current revision"));
    assert!(error(store.propose_rollback("missing", 1)).contains("not found"));

    let second = approve(
        &store,
        edit(
            first,
            vec![put("SKILL.md", &skill_md("Build, test, then ship."))],
        ),
    );
    let stale = store.propose_rollback("deploy", first).unwrap();
    approve(
        &store,
        edit(second, vec![put("SKILL.md", &skill_md("Ship carefully."))]),
    );
    assert!(
        store.resolve(&stale.id, &stale.revision, true).is_err(),
        "a rollback proposed before another change cannot overwrite it"
    );
    assert!(error(store.propose_rollback("deploy", 0)).contains("No copy of deploy at revision 0"));
}
