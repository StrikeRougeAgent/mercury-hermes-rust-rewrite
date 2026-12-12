use super::*;

#[test]
fn copied_source_move_checks_ownership_and_replays_only_the_exact_receipt() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let library = hermes_library::Library::open(temp.path().join("profile"))?;
    let workspace = temp.path().join("workspace");
    fs::create_dir(&workspace)?;
    let project = library.add_project(&workspace)?;
    let memory = crate::storage::open(&library, "default", true)?.unwrap();
    let (imported, message) = copy_chat(&memory, &library);
    let chat = &imported.session_id;
    let from = imported.binding;
    let head = imported.source_sha256;
    let target = library.create_session(Some(&project.id), Some("Destination binding"))?;
    let to = memory.binding_for_new_session(&target)?.unwrap();
    let (source, reader) = memory.route(&from)?;
    let (destination, target) = memory.route(&to)?;
    assert_ne!(source, destination);
    assert!(memory.check_move_source(&from, &to, "missing").is_err());
    assert!(memory.check_move_source(&to, &from, chat).is_err());

    let same_owner = memory.move_source(&from, &from, chat, head, "same-owner")?;
    assert_eq!(same_owner.resulting_head, head);
    assert!(!same_owner.source_work && !same_owner.destination_work && same_owner.work_phy.is_none());
    let path = memory.source_path(chat)?;
    let saved: CopiedSource = read_state(File::open(&path)?)?;
    assert_eq!(saved.import_id, imported.import_id);

    let identities = memory.directory.join("embedding-identities-v1");
    ensure_directory(&identities)?;
    save_new_state(&identities.join(format!("{source}.json")), &json!({
        "provider":"fixture", "model":"fixture", "dimensions":2, "normalization":"none",
        "input_type_handling":"shared"
    }))?;
    memory.check_move_source(&from, &to, chat)?;
    let scope = HermesCopyScope::new(from.profile_id.clone(), chat.clone())?;
    assert!(reader.read_hermes_copy_source(source, &scope, head, &message, &message)?.is_some());
    let moved = memory.move_source(&from, &to, chat, head, "transfer")?;
    assert!(reader.read_hermes_copy_source(source, &scope, head, &message, &message)?.is_none());
    assert!(target.read_hermes_copy_source(destination, &scope, moved.resulting_head, &message, &message)?.is_some());
    let mut saved: CopiedSource = read_state(File::open(&path)?)?;
    assert!(saved.binding == to);
    assert_eq!(saved.source_sha256, moved.resulting_head);
    assert_eq!(saved.import_id, "move:transfer");
    assert!(saved.latest_import.is_none());

    let retried = memory.move_source(&from, &to, chat, head, "transfer")?;
    assert_eq!(serde_json::to_value(retried)?, serde_json::to_value(&moved)?);
    let wrong_id = memory.move_source(&from, &to, chat, head, "different").unwrap_err();
    assert!(wrong_id.to_string().contains("Memory source has changed owners"), "{wrong_id}");

    saved.binding = from.clone();
    save_state(&path, &saved, true)?;
    let reconciled = memory.move_source(&from, &to, chat, head, "transfer")?;
    assert_eq!(serde_json::to_value(reconciled)?, serde_json::to_value(&moved)?);
    let mut saved: CopiedSource = read_state(File::open(&path)?)?;
    assert!(saved.binding == to);
    saved.source_sha256 = [0; 32];
    save_state(&path, &saved, true)?;
    let wrong_head = memory.move_source(&from, &to, chat, head, "transfer").unwrap_err();
    assert!(wrong_head.to_string().contains("Saved move receipt changed"), "{wrong_head}");
    Ok(())
}
