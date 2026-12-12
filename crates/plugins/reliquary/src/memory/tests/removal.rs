use super::*;

fn copy_exists(memory: &EmbeddedMemory, source: &CopiedSource, message: &str) -> bool {
    let (owner, instance) = memory.route(&source.binding).unwrap();
    let scope = HermesCopyScope::new(source.binding.profile_id.clone(), source.session_id.clone()).unwrap();
    instance.read_hermes_copy_source(owner, &scope, source.source_sha256, message, message).unwrap().is_some()
}

#[test]
fn removal_requires_a_receipt_for_the_exact_copy_and_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let library = hermes_library::Library::open(temp.path().join("profile")).unwrap();
    let memory = crate::storage::open(&library, "default", true).unwrap().unwrap();
    let (mut source, message) = copy_chat(&memory, &library);
    let (other, _) = copy_chat(&memory, &library);
    assert_ne!(source.source_sha256, other.source_sha256);
    assert!(copy_exists(&memory, &source, &message));
    let path = memory.source_path(&source.session_id).unwrap();
    let import_id = std::mem::replace(&mut source.import_id, other.import_id);
    let config = Config::default();

    assert!(!memory.tombstone_source(&path, &mut source, &config).unwrap());
    let fenced: CopiedSource = read_state(File::open(&path).unwrap()).unwrap();
    assert!(fenced.terminal && !fenced.tombstoned);
    assert!(copy_exists(&memory, &source, &message));

    source.import_id = import_id;
    assert!(memory.tombstone_source(&path, &mut source, &config).unwrap());
    assert!(!copy_exists(&memory, &source, &message));
    assert!(read_state::<CopiedSource>(File::open(&path).unwrap()).unwrap().tombstoned);
    source.binding.principal_id = "different principal".into();
    assert!(memory.tombstone_source(&path, &mut source, &config).unwrap());
}

#[test]
fn moved_copy_is_removed_without_a_local_import_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let library = hermes_library::Library::open(temp.path().join("profile")).unwrap();
    let memory = crate::storage::open(&library, "default", true).unwrap().unwrap();
    let (mut source, message) = copy_chat(&memory, &library);
    assert!(copy_exists(&memory, &source, &message));
    source.import_id = "move:fixture".into();
    source.latest_import = None;
    let path = memory.source_path(&source.session_id).unwrap();

    assert!(memory.tombstone_source(&path, &mut source, &Config::default()).unwrap());
    assert!(!copy_exists(&memory, &source, &message));
}

#[test]
fn removal_reports_an_invalid_latest_import_before_deleting() {
    let temp = tempfile::tempdir().unwrap();
    let library = hermes_library::Library::open(temp.path().join("profile")).unwrap();
    let memory = crate::storage::open(&library, "default", true).unwrap().unwrap();
    let (mut source, message) = copy_chat(&memory, &library);
    source.latest_import = Some("invalid".into());
    let path = memory.source_path(&source.session_id).unwrap();

    let error = memory.tombstone_source(&path, &mut source, &Config::default()).unwrap_err();
    assert!(error.to_string().contains("invalid native import ID"), "{error}");
    assert!(copy_exists(&memory, &source, &message));
}
