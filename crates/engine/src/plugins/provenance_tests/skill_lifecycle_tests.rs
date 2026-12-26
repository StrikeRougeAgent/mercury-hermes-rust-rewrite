use super::*;
use crate::managed_skills::{FileEdit, Operation, SkillAction, Store};

const ID: &str = "catalog:plugin/tiny/example";
const FIRST: &str = "---\nname: example\ndescription: Example\n---\nOriginal instructions\n";
const SECOND: &str = "---\nname: example\ndescription: Example\n---\nUpdated instructions\n";

fn install_guide(root: &Path, version: &str, content: &str) {
    let work = tempfile::tempdir().unwrap();
    let source = work.path();
    let skill = source.join("skills/example");
    fs::create_dir_all(&skill).unwrap();
    fs::write(source.join("plugin.json"), r#"{"name":"tiny"}"#).unwrap();
    fs::write(skill.join("SKILL.md"), content).unwrap();
    install_checkout(
        root,
        &entry(&version.repeat(40), ""),
        source,
        None,
        |_, _| panic!("No dependencies in a text skill"),
    )
    .unwrap();
}

fn page(root: &Path) -> Result<Value> {
    crate::merge_skills(
        root,
        "skill_view",
        &json!({"name": ID}),
        Err(anyhow::anyhow!("no local guide")),
    )
}

fn deliver(root: &Path, mut value: Value) -> Value {
    let read = crate::skill_use(&mut value).unwrap();
    let output = crate::record_delivered_skill_page(root, read, value.to_string()).unwrap();
    serde_json::from_str(&output).unwrap()
}

#[test]
fn a_pending_plugin_page_cannot_outlive_an_update_or_revocation() {
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    install_guide(root, "a", FIRST);
    let first = page(root).unwrap();
    assert!(
        deliver(root, first.clone())["content"]
            .as_str()
            .unwrap()
            .contains("Original instructions")
    );
    install_guide(root, "b", SECOND);
    let stale = deliver(root, first);
    assert!(
        stale.get("content").is_none() && stale["error"].is_string(),
        "{stale}"
    );
    let current = page(root).unwrap();
    assert!(
        deliver(root, current.clone())["content"]
            .as_str()
            .unwrap()
            .contains("Updated instructions")
    );
    crate::skill_catalog::enable(root, "plugin/tiny/example", false).unwrap();
    assert!(deliver(root, current.clone()).get("content").is_none());
    crate::skill_catalog::enable(root, "plugin/tiny/example", true).unwrap();
    let mut receipt = current.clone();
    set_enabled(root, "tiny", false).unwrap();
    assert!(page(root).is_err());
    let revoked = deliver(root, current);
    assert!(
        revoked.get("content").is_none() && revoked["error"].is_string(),
        "{revoked}"
    );
    assert!(crate::record_skill_read(root, &mut receipt).is_err());
    set_enabled(root, "tiny", true).unwrap();
    let active = crate::skill_catalog::installed_skills(root).unwrap();
    let graph = Store::new(root)
        .learning_graph(&active, Some("example"), 0, 20, 0, 20)
        .unwrap();
    let rows = graph["skills"].as_array().unwrap();
    let guide = rows.iter().find(|row| row["id"] == ID).unwrap();
    let history = guide["usage"].as_array().unwrap();
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|row| row["read_count"] == 1));
    let pending = page(root).unwrap();
    uninstall(root, "tiny").unwrap();
    assert!(deliver(root, pending).get("content").is_none());
}

fn approve(store: &Store, expected_revision: Option<u64>, text: &str) -> u64 {
    let action = if expected_revision.is_some() {
        SkillAction::Edit
    } else {
        SkillAction::Create
    };
    let review = store
        .propose(vec![Operation {
            name: "example".into(),
            action,
            expected_revision,
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content: text.into(),
            }],
        }])
        .unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    store.read_snapshot("example").unwrap().skill.revision
}

#[test]
fn reviewing_a_profile_rollback_never_reinstates_a_revoked_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("one");
    let other = dir.path().join("two");
    for profile in [&root, &other] {
        install_guide(profile, "a", FIRST);
    }
    let author = Store::new(&root);
    let first = approve(&author, None, FIRST);
    let second = approve(&author, Some(first), SECOND);
    let separate = approve(&Store::new(&other), None, SECOND);
    let reviewer = Store::new(&root);
    let pending = reviewer.propose_rollback("example", first).unwrap();
    install_guide(&root, "b", SECOND);
    assert!(
        page(&root).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Updated instructions")
    );
    uninstall(&root, "tiny").unwrap();
    let before = author.read_snapshot("example").unwrap();
    assert_eq!(before.skill.revision, second);
    assert_eq!(before.files["SKILL.md"], SECOND);
    reviewer
        .resolve(&pending.id, &pending.revision, true)
        .unwrap();
    drop((author, reviewer));
    let reopened = Store::new(&root);
    let after = reopened.read_snapshot("example").unwrap();
    assert!(after.skill.revision > second);
    assert_eq!(after.files["SKILL.md"], FIRST);
    assert!(page(&root).is_err());
    assert!(installed(&root).unwrap().is_empty());
    assert!(
        page(&other).unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("Original instructions")
    );
    let unaffected = Store::new(&other).read_snapshot("example").unwrap();
    assert_eq!(unaffected.skill.revision, separate);
    assert_eq!(unaffected.files["SKILL.md"], SECOND);
}

#[test]
fn revocation_while_waiting_for_the_usage_writer_suppresses_the_page_and_count() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    static BLOCKED: AtomicBool = AtomicBool::new(false);
    fn busy(attempt: i32) -> bool {
        BLOCKED.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(5));
        attempt < 1000
    }

    for change in [
        "disable skill",
        "disable plugin",
        "revoke policy",
        "replace page",
    ] {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        install_guide(root, "a", FIRST);
        let pending = page(root).unwrap();
        let mut db = crate::db::open(root).unwrap();
        let held = crate::db::writing(&mut db).unwrap();
        BLOCKED.store(false, Ordering::SeqCst);
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(move || {
                Store::on_next_usage_busy(busy);
                deliver(root, pending)
            });
            // Confirm SQLite reached the reserved writer before changing access.
            let deadline = Instant::now() + Duration::from_secs(5);
            while !BLOCKED.load(Ordering::SeqCst) {
                assert!(
                    Instant::now() < deadline,
                    "delivery did not reach the writer"
                );
                std::thread::yield_now();
            }
            match change {
                "disable skill" => {
                    crate::skill_catalog::enable(root, "plugin/tiny/example", false).unwrap();
                }
                "disable plugin" => set_enabled(root, "tiny", false).unwrap(),
                "revoke policy" => {
                    let policy: PluginPolicy = serde_json::from_value(json!({
                        "revocations":[{"kind":"plugin","name":"tiny"}]
                    }))
                    .unwrap();
                    write_policy(root, &policy).unwrap();
                }
                "replace page" => install_guide(root, "b", SECOND),
                _ => unreachable!(),
            }
            if change == "replace page" {
                assert!(
                    page(root).unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .contains("Updated instructions")
                );
            } else {
                assert!(page(root).is_err());
            }
            held.commit().unwrap();
            worker.join().unwrap()
        });
        let count: i64 = db
            .query_row(
                "SELECT coalesce(sum(read_count), 0) FROM skill_usage WHERE id = ?1",
                [ID],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            result["error"]
                .as_str()
                .is_some_and(|error| error.contains("This plugin skill"))
                && result.get("content").is_none()
                && count == 0,
            "{change}: {result}, read count {count}"
        );
    }
}
