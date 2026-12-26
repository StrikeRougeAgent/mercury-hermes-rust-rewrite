use super::*;

fn archive(dir: &Path, name: &str, count: usize) -> PathBuf {
    let source = Library::open(dir.join(name)).unwrap();
    for index in 0..count {
        source
            .create_session(None, Some(&format!("{name} {index}")))
            .unwrap();
    }
    let path = dir.join(format!("{name}.json"));
    source.export_native_backup(&path).unwrap();
    path
}

#[test]
fn an_unacknowledged_commit_replays_its_own_report_after_another_import() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("destination")).unwrap();
    let first = archive(dir.path(), "first", 2);
    let second = archive(dir.path(), "second", 1);
    let request = library.review_native_backup(&first).unwrap();
    let operation = request.operation_id().to_owned();
    assert_eq!(request.summary().sessions, 2);
    let result = library.restore_native_backup(&request).unwrap();
    assert_eq!(result.sessions, 2);
    assert_eq!(
        result.recovery_directory.file_name().unwrap(),
        operation.as_str()
    );
    let marker = result.recovery_directory.join("complete.json");
    let original = fs::read(&marker).unwrap();
    fs::remove_file(&marker).unwrap();
    let next = library
        .restore_native_backup(&library.review_native_backup(&second).unwrap())
        .unwrap();
    assert_ne!(result.recovery_directory, next.recovery_directory);
    assert_eq!(next.sessions, 1);
    drop(request);
    drop(library);

    let reopened = Library::open(dir.path().join("destination")).unwrap();
    let retry = reopened.review_native_backup(&first).unwrap();
    assert_eq!(retry.operation_id(), operation);
    let replay = reopened.restore_native_backup(&retry).unwrap();
    assert_eq!(replay.sessions, 2);
    assert_eq!(replay.recovery_directory, result.recovery_directory);
    assert_eq!(fs::read(marker).unwrap(), original);
    assert_eq!(reopened.sessions(None).unwrap().len(), 3);
    assert_eq!(
        fs::read_dir(reopened.root().join("backup-imports"))
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn starting_a_restore_serializes_retries_and_a_second_archive() {
    use std::sync::mpsc;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let library = Library::open(&target).unwrap();
    let client = Library::open(&target).unwrap();
    let other = Library::open(&target).unwrap();
    let first = archive(dir.path(), "first", 2);
    let second = archive(dir.path(), "second", 1);
    let request = library.review_native_backup(&first).unwrap();
    let retry = client.review_native_backup(&first).unwrap();
    let next = other.review_native_backup(&second).unwrap();
    assert_eq!(request.operation_id(), retry.operation_id());
    let (ready, starting) = mpsc::channel();
    let (sent, replies) = mpsc::channel();
    let mut workers = vec![];
    library
        .holding_catalog(|| {
            // The first worker has reserved its chats but written no files.
            library.locked_catalog(true, |catalog| {
                library.reserve_restore(catalog, &request.plan, &request.operation)
            })?;
            for (owner, plan) in [(client, retry), (other, next)] {
                let ready = ready.clone();
                let sent = sent.clone();
                workers.push(std::thread::spawn(move || {
                    ready.send(()).unwrap();
                    sent.send(owner.restore_native_backup(&plan).unwrap())
                        .unwrap();
                }));
            }
            for _ in 0..2 {
                starting.recv().unwrap();
            }
            let lock = File::open(target.join("library.lock"))?;
            assert!(lock.try_lock_exclusive().is_err());
            assert!(!target.join("backup-imports").exists());
            library.commit_restore(
                &request.destination,
                &request.operation,
                |catalog, pending| {
                    let folder = library.recovery_copy(&request.plan, &request.operation)?;
                    let count =
                        library.restore_chats(&request.plan, catalog, &pending.chats, &folder)?;
                    assert_eq!(fs::read_dir(target.join("backup-imports"))?.count(), 1);
                    assert!(matches!(replies.try_recv(), Err(mpsc::TryRecvError::Empty)));
                    Ok(count)
                },
            )?;
            Ok(())
        })
        .unwrap();
    for worker in workers {
        worker.join().unwrap();
    }
    let reports = replies.try_iter().collect::<Vec<_>>();
    assert_eq!(reports.len(), 2);
    let original = library.restore_native_backup(&request).unwrap();
    assert_eq!(original.sessions, 2);
    assert!(
        reports
            .iter()
            .any(|r| r.recovery_directory == original.recovery_directory && r.sessions == 2)
    );
    assert!(
        reports
            .iter()
            .any(|r| r.recovery_directory != original.recovery_directory && r.sessions == 1)
    );
    assert_eq!(library.sessions(None).unwrap().len(), 3);
    assert_eq!(
        fs::read_dir(target.join("backup-imports")).unwrap().count(),
        2
    );
}

#[test]
fn interrupted_worker_restarts_before_publication_without_orphans() {
    const CHILD: &str = "MERCURY_TEST_RESTORE_CHILD";
    if let Some(folder) = std::env::var_os(CHILD) {
        let root = PathBuf::from(folder);
        let library = Library::open(root.join("target")).unwrap();
        let request = library
            .review_native_backup(&root.join("source.json"))
            .unwrap();
        library
            .holding_catalog(|| {
                library.locked_catalog(true, |catalog| {
                    library.reserve_restore(catalog, &request.plan, &request.operation)
                })?;
                library.commit_restore(
                    &request.destination,
                    &request.operation,
                    |catalog, pending| {
                        let recovery = library.recovery_copy(&request.plan, &request.operation)?;
                        let count = library.restore_chats(
                            &request.plan,
                            catalog,
                            &pending.chats,
                            &recovery,
                        )?;
                        assert_eq!(count, 2);
                        // Leave both database and filesystem writes behind without unwinding.
                        std::process::exit(81);
                    },
                )
            })
            .unwrap();
        panic!("worker should have exited");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = archive(dir.path(), "source", 2);
    let root = dir.path().join("target");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "native_backup::restore::tests::interrupted_worker_restarts_before_publication_without_orphans"])
        .env(CHILD, dir.path()).status().unwrap();
    assert_eq!(status.code(), Some(81));
    let library = Library::open(&root).unwrap();
    let request = library.review_native_backup(&path).unwrap();
    assert!(library.sessions(None).unwrap().is_empty());
    assert_eq!(fs::read_dir(root.join("sessions")).unwrap().count(), 2);
    let previous = library
        .with_catalog(false, |catalog| {
            let pending = catalog.pending_restore.as_ref().unwrap();
            assert_eq!(pending.operation, request.operation_id());
            Ok(pending.chats.clone())
        })
        .unwrap();
    let report = library.restore_native_backup(&request).unwrap();
    assert_eq!(report.sessions, 2);
    assert_eq!(fs::read_dir(root.join("sessions")).unwrap().count(), 2);
    assert_eq!(
        fs::read_dir(root.join("backup-imports")).unwrap().count(),
        1
    );
    for id in previous.values() {
        assert!(!root.join("sessions").join(id).exists());
    }
    assert_eq!(library.sessions(None).unwrap().len(), 2);
    library
        .with_catalog(false, |catalog| {
            assert!(catalog.pending_restore.is_none());
            assert_eq!(catalog.restore_receipts.len(), 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn failed_preflight_does_not_change_the_last_recovery_point() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("local")).unwrap();
    let previous = library
        .review_native_backup(&archive(dir.path(), "first", 1))
        .unwrap();
    let report = library.restore_native_backup(&previous).unwrap();
    let recovery = report.recovery_directory;
    let marker = fs::read(recovery.join("complete.json")).unwrap();
    let manifest = fs::read(recovery.join("manifest.json")).unwrap();
    let mut next = library
        .review_native_backup(&archive(dir.path(), "second", 1))
        .unwrap();
    next.plan.archive.version = 999;
    assert!(library.restore_native_backup(&next).is_err());
    assert_eq!(fs::read(recovery.join("complete.json")).unwrap(), marker);
    assert_eq!(fs::read(recovery.join("manifest.json")).unwrap(), manifest);
    let replay = library.restore_native_backup(&previous).unwrap();
    assert_eq!(replay.recovery_directory, recovery);
    assert_eq!(replay.sessions, 1);
    assert_eq!(
        fs::read_dir(library.root().join("backup-imports"))
            .unwrap()
            .count(),
        1
    );
    assert_eq!(library.sessions(None).unwrap().len(), 1);
}

#[test]
fn a_request_rejects_another_profile_and_a_reused_name() {
    let dir = tempfile::tempdir().unwrap();
    let archive = archive(dir.path(), "source", 1);
    let registry = Library::open(dir.path().join("registry")).unwrap();
    let path = registry.create_profile("work").unwrap().path;
    let a = Library::open(&path).unwrap();
    let request = a.review_native_backup(&archive).unwrap();
    assert!(request.is_for(&a));
    assert!(!request.is_for(&registry));
    assert!(registry.restore_native_backup(&request).is_err());
    registry.delete_profile("work").unwrap();
    assert!(a.restore_native_backup(&request).is_err());
    assert!(!path.exists());
    registry.create_profile("work").unwrap();
    let b = Library::open(&path).unwrap();
    assert!(!request.is_for(&b));
    assert!(b.restore_native_backup(&request).is_err());
    assert!(a.restore_native_backup(&request).is_err());
    assert!(b.sessions(None).unwrap().is_empty());
    assert!(!path.join("backup-imports").exists());
    let fresh = b.review_native_backup(&archive).unwrap();
    assert_ne!(fresh.operation_id(), request.operation_id());
    assert_eq!(b.restore_native_backup(&fresh).unwrap().sessions, 1);
}

#[test]
fn publication_rechecks_the_live_identity_after_staging() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Library::open(dir.path().join("registry")).unwrap();
    let path = registry.create_profile("work").unwrap().path;
    let library = Library::open(&path).unwrap();
    let request = library
        .review_native_backup(&archive(dir.path(), "source", 1))
        .unwrap();
    let previous = fs::read(path.join(mercury_engine::profile_home::IDENTITY_FILE)).unwrap();
    library
        .holding_catalog(|| {
            library.locked_catalog(true, |catalog| {
                library.reserve_restore(catalog, &request.plan, &request.operation)
            })?;
            let result = library.commit_restore(
                &request.destination,
                request.operation_id(),
                |catalog, pending| {
                    let recovery = library.recovery_copy(&request.plan, &request.operation)?;
                    let count =
                        library.restore_chats(&request.plan, catalog, &pending.chats, &recovery)?;
                    assert_eq!(count, 1);
                    mercury_engine::profile_home::write_identity(&path)?;
                    Ok(count)
                },
            );
            assert!(result.is_err());
            library.locked_catalog(false, |catalog| {
                assert!(catalog.sessions.is_empty());
                assert!(catalog.restore_receipts.is_empty());
                assert!(catalog.pending_restore.is_some());
                Ok(())
            })
        })
        .unwrap();
    assert!(library.restore_native_backup(&request).is_err());
    fs::write(
        path.join(mercury_engine::profile_home::IDENTITY_FILE),
        previous,
    )
    .unwrap();
    assert_eq!(library.restore_native_backup(&request).unwrap().sessions, 1);
}

#[test]
fn the_same_default_path_and_profile_id_cannot_reuse_a_previous_review() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("home");
    let first = Library::open(&path).unwrap();
    let backup = archive(dir.path(), "source", 1);
    let request = first.review_native_backup(&backup).unwrap();
    assert!(request.is_for(&Library::open(&path).unwrap()));
    fs::rename(&path, dir.path().join("retired")).unwrap();
    let current = Library::open(&path).unwrap();
    assert_eq!(first.identity(), None);
    assert_eq!(current.identity(), None);
    assert!(!request.is_for(&first));
    assert!(!request.is_for(&current));
    assert!(current.restore_native_backup(&request).is_err());
    let new = current.review_native_backup(&backup).unwrap();
    assert_ne!(new.operation_id(), request.operation_id());
    assert_eq!(current.restore_native_backup(&new).unwrap().sessions, 1);
}

#[cfg(unix)]
#[test]
fn a_replaced_default_home_or_redirected_sessions_directory_is_never_a_destination() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("target");
    let first = Library::open(&root).unwrap();
    let path = archive(dir.path(), "source", 1);
    let request = first.review_native_backup(&path).unwrap();
    fs::rename(&root, dir.path().join("old")).unwrap();
    let replacement = Library::open(&root).unwrap();
    assert!(replacement.restore_native_backup(&request).is_err());
    assert!(first.restore_native_backup(&request).is_err());
    let valid = replacement.review_native_backup(&path).unwrap();
    assert_ne!(request.operation_id(), valid.operation_id());
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    for name in ["sessions", "backup-imports"] {
        let local = root.join(name);
        if local.exists() {
            fs::remove_dir(&local).unwrap();
        }
        std::os::unix::fs::symlink(&elsewhere, &local).unwrap();
        assert!(replacement.restore_native_backup(&valid).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_file(local).unwrap();
        fs::create_dir(root.join(name)).unwrap();
    }
    assert!(replacement.sessions(None).unwrap().is_empty());
}

#[test]
fn cleanup_refuses_a_published_chat_a_recovery_point_or_an_untrusted_path() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("target")).unwrap();
    let path = archive(dir.path(), "source", 1);
    let first = library.review_native_backup(&path).unwrap();
    let report = library.restore_native_backup(&first).unwrap();
    let chat = library.sessions(None).unwrap().remove(0);
    let operation = first.destination.operation("new").unwrap();
    let keep = library.root().join("sessions").join("chat-staged");
    fs::create_dir(&keep).unwrap();
    for (id, saved) in [
        ("../outside", &operation),
        ("other", &operation),
        (&chat.id, &operation),
        ("chat-staged", &first.operation),
        ("chat-staged", &"../bad".to_owned()),
    ] {
        let result = library.with_catalog(false, |catalog| {
            catalog.pending_restore = Some(Reservation {
                operation: saved.clone(),
                chats: BTreeMap::from([
                    ("a".into(), "chat-staged".into()),
                    ("b".into(), id.to_owned()),
                ]),
            });
            library.discard_unfinished_restore(catalog)
        });
        assert!(result.is_err(), "invalid reservation was accepted");
        assert!(keep.exists() && chat.directory.exists());
        assert!(report.recovery_directory.join("complete.json").exists());
    }
}

#[test]
fn reviewed_memory_names_match_the_files_restored_even_after_source_replacement() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = Library::open(dir.path().join("original"))?;
    let home = Library::open(dir.path().join("destination"))?;
    fs::write(source.root().join("SOUL.md"), "original")?;
    fs::write(home.root().join("SOUL.md"), "current")?;
    let path = dir.path().join("reviewed.json");
    source.export_native_backup(&path)?;
    let reviewed = home.review_native_backup(&path)?;
    fs::remove_file(&path)?;
    fs::remove_file(source.root().join("SOUL.md"))?;
    source.export_native_backup(&path)?;
    assert!(
        home.review_native_backup(&path)?
            .memory_recovery_files()
            .is_empty()
    );
    assert_eq!(reviewed.memory_recovery_files(), ["SOUL.md"]);
    let report = home.restore_native_backup(&reviewed)?;
    let recovered = report.recovery_directory.join("profile/SOUL.md");
    assert_eq!(fs::read_to_string(recovered)?, "original");
    assert_eq!(fs::read_to_string(home.root().join("SOUL.md"))?, "current");
    Ok(())
}
