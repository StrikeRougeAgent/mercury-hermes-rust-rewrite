use hermes_engine::{plugins::{self, CatalogEntry, Installed, PluginProvenance, PluginSource}, skill_catalog};
use std::{fs, path::Path};

const FIRST: &str = "plugin/example/first";
const SECOND: &str = "plugin/example/second";
const STANDALONE: &str = "standalone/kept";

fn fixture(root: &Path, second: bool) {
    let checkout = root.join("plugins/example");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("plugin.json"), r#"{"name":"example"}"#).unwrap();
    let pin = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/plugins".into(), sha: "f".repeat(40), ..Default::default()
    }).unwrap();
    let record = Installed {
        name: "example".into(), sha: pin.commit.clone(), enabled: true, skills: vec!["first".into(), "second".into()],
        provenance: Some(PluginProvenance::capture(pin, &checkout, &[], None).unwrap()),
        ..Default::default()
    };
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&vec![record]).unwrap()).unwrap();
    let mut docs = vec![(FIRST.into(), "first document".into())];
    if second { docs.push((SECOND.into(), "second document".into())); }
    skill_catalog::put_documents(root, "plugin/example/", docs).unwrap();
    skill_catalog::put_documents(root, "standalone/", vec![(STANDALONE.into(), "standalone".into())]).unwrap();
    skill_catalog::enable(root, STANDALONE, false).unwrap();
}

#[test]
fn disable_succeeds_with_missing_document_without_writing_skill_store() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root, false);
    let before = fs::read(root.join("desktop-skills.json")).unwrap();
    plugins::set_enabled(root, "example", false).unwrap();
    assert_eq!(fs::read(root.join("desktop-skills.json")).unwrap(), before);
    assert!(skill_catalog::status(root).unwrap().disabled.contains(FIRST));
    skill_catalog::put_documents(root, "plugin/example/", vec![(FIRST.into(), "first".into()), (SECOND.into(), "second".into())]).unwrap();
    let status = skill_catalog::status(root).unwrap();
    assert!(status.disabled.contains(FIRST) && status.disabled.contains(SECOND));
    assert!(status.disabled.contains(STANDALONE));
}

#[test]
fn failed_enable_stays_disabled_and_retry_clears_group_flags() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root, true);
    skill_catalog::enable(root, FIRST, false).unwrap();
    skill_catalog::enable(root, SECOND, false).unwrap();
    fs::remove_file(root.join("desktop-skills.lock")).unwrap();
    fs::create_dir(root.join("desktop-skills.lock")).unwrap();
    plugins::set_enabled(root, "example", false).unwrap();
    assert!(plugins::set_enabled(root, "example", true).is_err());
    assert!(!plugins::installed(root).unwrap()[0].enabled);
    let status = skill_catalog::status(root).unwrap();
    assert!(status.disabled.contains(FIRST) && status.disabled.contains(SECOND));
    fs::remove_dir(root.join("desktop-skills.lock")).unwrap();
    plugins::set_enabled(root, "example", true).unwrap();
    let status = skill_catalog::status(root).unwrap();
    assert!(!status.disabled.contains(FIRST) && !status.disabled.contains(SECOND));
    assert!(status.disabled.contains(STANDALONE));
}
