#[cfg(all(test, unix))]
mod probe_tests {
    #[test]
    fn the_probe_runs_a_hermes_path_with_spaces_and_runs_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("My Tools");
        std::fs::create_dir(&folder).unwrap();
        let hermes = folder.join("hermes; touch pwned");
        std::fs::write(&hermes, "#!/bin/sh\necho 'Hermes Agent v9'\n").unwrap();
        std::fs::set_permissions(&hermes, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new("sh").current_dir(dir.path())
            .arg("-c").arg(super::super::probe_script(hermes.to_str().unwrap())).output().unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("Hermes Agent v9"), "{output:?}");
        assert!(!dir.path().join("pwned").exists());
    }
}

#[cfg(test)]
mod registry_persistence_tests {
    use super::super::*;
    use crate::gateway_registry::Gateway;

    /// A connection file written by Mercury 0.2 and earlier.
    fn version_one_file(root: &Path) {
        std::fs::write(root.join("connection.json"), br#"{"mode":"remote","url":"https://work.example","saved":[{"name":"Work","mode":"remote","url":"https://work.example"},{"name":"Home","mode":"remote","url":"https://home.example"}]}"#).unwrap();
    }

    #[test]
    fn a_version_one_file_loads_as_one_row_per_gateway_with_the_selection_active() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let state = State::load(root);
        assert_eq!(state.config.registry.gateways.len(), 2, "the duplicate selection is not a third row");
        assert_eq!(state.config.registry.active().unwrap().label, "Work");
        assert_eq!(state.config.url, "https://work.example");
        assert_eq!(state.config.mode, Mode::Remote);
        let ids: Vec<_> = state.config.registry.gateways.iter().map(|gateway| gateway.id.clone()).collect();
        let reloaded = State::load(root);
        assert_eq!(ids, reloaded.config.registry.gateways.iter().map(|gateway| gateway.id.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn saving_edits_the_active_row_instead_of_appending_a_second_one() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut state = State::load(root);
        let work = state.config.registry.active().unwrap().id.clone();
        state.selected_mode = Mode::Remote;
        state.draft_url = "https://work.example/mercury".into();
        state.save_selected(root).unwrap();
        assert_eq!(state.config.registry.gateways.len(), 2);
        assert_eq!(state.config.registry.active.as_deref(), Some(work.as_str()), "the row keeps its identity across a save");
        assert_eq!(state.config.registry.active().unwrap().url, "https://work.example/mercury");
        let written: Config = serde_json::from_slice(&std::fs::read(root.join("connection.json")).unwrap()).unwrap();
        assert_eq!(written.registry.gateways.len(), 2);
        assert!(written.legacy.is_empty(), "version one's empty list is not written back");
        assert_eq!(written.registry.active(), state.config.registry.active(), "the registry is what the file carries");
    }

    #[test]
    fn a_retyped_path_keeps_the_token_and_another_host_retires_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        save_token(root, "https://work.example", "sealed-session").unwrap();
        let mut state = State::load(root);
        state.selected_mode = Mode::Remote;
        state.draft_url = "https://work.example/mercury".into();
        state.save_selected(root).unwrap();
        assert_eq!(saved_token(root, "https://work.example/mercury").unwrap(), "sealed-session");
        assert_eq!(saved_token(root, "https://work.example").unwrap(), "", "the token moved rather than copied");
        state.draft_url = "https://rebuilt.example".into();
        state.save_selected(root).unwrap();
        assert_eq!(saved_token(root, "https://work.example/mercury").unwrap(), "", "a token never follows an edit to another server");
        assert_eq!(saved_token(root, "https://rebuilt.example").unwrap(), "");
    }

    #[test]
    fn saving_onto_a_row_that_already_reaches_the_gateway_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut state = State::load(root);
        let before = state.config.registry.clone();
        state.selected_mode = Mode::Remote;
        state.draft_url = "https://home.example".into();
        let error = state.save_selected(root).unwrap_err();
        assert!(error.contains("Home"), "{error}");
        assert_eq!(state.config.registry, before, "a refused save changes nothing");
    }

    #[test]
    fn the_active_row_follows_a_switch_to_another_saved_gateway() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut state = State::load(root);
        let home = state.config.registry.gateways.iter().find(|gateway| gateway.label == "Home").unwrap().id.clone();
        state.adopt(root, &home).unwrap();
        assert_eq!(state.config.url, "https://home.example");
        assert_eq!(state.config.registry.active.as_deref(), Some(home.as_str()));
        assert!(state.config.registry.get(&home).unwrap().used.is_some(), "the row records when it was last used");
        let written: Config = serde_json::from_slice(&std::fs::read(root.join("connection.json")).unwrap()).unwrap();
        assert_eq!(written.registry.active.as_deref(), Some(home.as_str()));
    }

    #[test]
    fn a_removed_row_no_longer_holds_the_profile_open() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        save_token(root, "https://home.example", "home-session").unwrap();
        let mut state = State::load(root);
        let work = state.config.registry.active().unwrap().id.clone();
        let home = state.config.registry.gateways.iter().find(|gateway| gateway.label == "Home").unwrap().id.clone();
        let mut config = state.config.clone();
        let removed = config.registry.remove(&home).unwrap();
        if owns_token(&removed) && config.registry.sharing_target(&removed.url, None).is_none() { delete_token(root, &removed.url).unwrap(); }
        state.install_config(root, config).unwrap();
        assert_eq!(state.config.registry.gateways.len(), 1);
        assert_eq!(saved_token(root, "https://home.example").unwrap(), "", "removing a row retires its token");
        assert_eq!(state.config.registry.active.as_deref(), Some(work.as_str()), "removing an idle row does not move the selection");
    }

    #[test]
    fn a_local_entry_cannot_be_saved_twice() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut state = State::load(root);
        let mut config = state.config.clone();
        config.registry.add(Gateway { mode: Mode::Local, ..Default::default() }).unwrap();
        let error = config.registry.add(Gateway { label: "Second".into(), mode: Mode::Local, ..Default::default() }).unwrap_err();
        assert!(error.contains("already saved"), "{error}");
        state.install_config(root, config).unwrap();
        state.select_mode(root, Mode::Local);
        assert_eq!(state.config.mode, Mode::Local);
        assert!(state.config.url.is_empty(), "local selection leaves no remote target behind");
        assert_eq!(state.config.registry.active().unwrap().mode, Mode::Local);
    }
}

#[cfg(test)]
mod connections_registry_tests {
    use super::super::*;
    use crate::gateway_registry::Gateway;

    fn version_one_file(root: &Path) {
        std::fs::write(root.join("connection.json"), br#"{"mode":"remote","url":"https://work.example","saved":[{"name":"Work","mode":"remote","url":"https://work.example"},{"name":"Home","mode":"remote","url":"https://home.example"}]}"#).unwrap();
    }

    #[test]
    fn the_list_is_local_first_then_alphabetical_and_searchable() {
        let mut registry = Registry::default();
        registry.add(Gateway { label: "zeta".into(), mode: Mode::Remote, url: "https://zeta.example".into(), ..Default::default() }).unwrap();
        registry.add(Gateway { label: "Alpha".into(), mode: Mode::Remote, url: "https://alpha.example".into(), ..Default::default() }).unwrap();
        registry.add(Gateway { mode: Mode::Local, ..Default::default() }).unwrap();
        registry.add(Gateway { label: "Builder".into(), mode: Mode::Ssh, ssh: Ssh { host: "builder.example".into(), port: "2222".into(), ..Default::default() }, ..Default::default() }).unwrap();
        let labels: Vec<String> = ordered_rows(&registry, "").into_iter().map(|gateway| gateway.label).collect();
        assert_eq!(labels, ["This computer", "Alpha", "Builder", "zeta"]);
        let found = ordered_rows(&registry, "BUILDER 2222");
        assert_eq!(found.len(), 1, "every word must match, case-insensitively");
        assert_eq!(found[0].label, "Builder");
        assert!(ordered_rows(&registry, "nothing").is_empty());
    }

    #[test]
    fn two_windows_merge_their_saved_gateways_instead_of_replacing_each_others() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut first = State::load(root);
        let mut second = State::load(root);
        let mut config = first.config.clone();
        config.registry.add(Gateway { label: "Builder".into(), mode: Mode::Ssh, ssh: Ssh { host: "builder.example".into(), ..Default::default() }, ..Default::default() }).unwrap();
        first.install_config(root, config).unwrap();
        // The second window still holds the list it loaded, and saves an edit to it.
        let mut config = second.config.clone();
        let work = config.registry.active().unwrap().id.clone();
        config.registry.rename(&work, "Desk").unwrap();
        second.install_config(root, config).unwrap();
        let reloaded = State::load(root);
        assert_eq!(reloaded.config.registry.gateways.len(), 3, "the row the first window added survives");
        assert!(reloaded.config.registry.gateways.iter().any(|gateway| gateway.label == "Builder"));
        assert_eq!(reloaded.config.registry.active().unwrap().label, "Desk", "the second window's edit wins for the row both held");
    }

    #[test]
    fn a_removed_row_is_not_read_back_from_the_file_it_was_removed_from() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut state = State::load(root);
        let home = state.config.registry.gateways.iter().find(|gateway| gateway.label == "Home").unwrap().id.clone();
        let mut config = state.config.clone();
        config.registry.remove(&home).unwrap();
        state.install_config(root, config).unwrap();
        assert_eq!(state.config.registry.gateways.len(), 1, "the merge runs after the deletion");
        assert!(state.config.registry.get(&home).is_none());
        let reloaded = State::load(root);
        assert!(reloaded.config.registry.get(&home).is_none(), "and the file no longer holds it");
    }

    #[test]
    fn a_stale_rename_cannot_restore_a_removed_row_or_erase_a_newer_edit() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut first = State::load(root);
        let mut stale = State::load(root);
        let mut oldest = State::load(root);
        let mut config = first.config.clone();
        let work = config.registry.active.clone().unwrap();
        let home = config.registry.gateways.iter().find(|row| row.label == "Home").unwrap().id.clone();
        config.registry.remove(&home).unwrap();
        first.install_config(root, config).unwrap();
        let mut config = stale.config.clone();
        config.registry.rename(&work, "Desk").unwrap();
        stale.install_config(root, config).unwrap();
        assert!(State::load(root).config.registry.get(&home).is_none());
        let mut config = oldest.config.clone();
        config.registry.rename(&work, "Stale").unwrap();
        assert!(oldest.install_config(root, config).is_err());
        assert!(oldest.adopt(root, &home).is_err());
        assert_eq!(State::load(root).config.registry.active().unwrap().label, "Desk");
    }

    #[test]
    fn removal_retires_the_token_only_after_the_row_is_gone() {
        use crate::interaction_tests::{element_texts, isolated_ui_test};
        isolated_ui_test(|| {
            let (mut app, _) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            version_one_file(&root);
            app.connections = State::load(&root);
            let work = app.connections.config.registry.active.clone().unwrap();
            let home = app.connections.config.registry.gateways.iter().find(|row| row.label == "Home").unwrap().id.clone();
            let url = "https://work.example";
            save_token(&root, url, "keep-me").unwrap();
            let rows = element_texts(view(&app));
            assert_eq!(rows.iter().filter(|s| s.as_str() == "Use").count(), 1);
            assert!(rows.iter().any(|s| s.contains("work.example") && s.contains("In use")));
            let _ = update(&mut app, Action::RenameStart(work.clone()));
            let rows = element_texts(view(&app));
            assert!(rows.iter().any(|s| s == "Cancel"));
            assert_eq!(rows.iter().filter(|s| s.as_str() == "Use").count(), 1);
            assert!(rows.iter().any(|s| s == "Home"));
            assert!(!rows.iter().any(|s| s == "Work"));
            std::fs::write(path(&root), b"{").unwrap();
            let _ = update(&mut app, Action::RemoveSaved(work.clone()));
            assert!(app.connections.result.as_ref().unwrap().is_err());
            assert_eq!(app.connections.selected_mode, Mode::Remote);
            assert_eq!(app.connections.draft_url, url);
            assert_eq!(saved_token(&root, url).unwrap(), "keep-me");
            version_one_file(&root);
            let _ = update(&mut app, Action::RemoveSaved(home));
            assert!(app.connections.renaming.is_some());
            assert_eq!(app.connections.config.url, url);
            let _ = update(&mut app, Action::RemoveSaved(work.clone()));
            assert!(app.connections.renaming.is_none());
            assert_eq!(app.connections.selected_mode, Mode::Local);
            assert!(State::load(&root).config.registry.get(&work).is_none());
            assert!(saved_token(&root, url).unwrap().is_empty());
        });
    }

    #[test]
    fn cloud_keys_distinguish_discovery_from_a_fixed_url_and_local_resets_ssh() {
        let cloud = Gateway { mode: Mode::Cloud, label: "Solo".into(), ..Default::default() };
        assert_eq!(crate::gateway_registry::key(&cloud), "cloud:solo");
        let cloud = Gateway { url: "https://HOST.example/".into(), ..cloud };
        assert_eq!(crate::gateway_registry::key(&cloud), "url:https://host.example");
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let mut state = State::load(root);
        state.selected_mode = Mode::Ssh;
        state.draft_ssh.host = "builder".into();
        state.draft_tls_ca = "ca.pem".into();
        state.save_selected(root).unwrap();
        state.select_mode(root, Mode::Local);
        assert_eq!(state.config.ssh, Ssh::default());
        assert_eq!(state.config.tls_ca, "");
    }

    #[test]
    fn independent_windows_preserve_new_rows_selection_and_deletions() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut first = State::load(root);
        let mut second = State::load(root);
        let home = second.config.registry.gateways.iter().find(|row| row.label == "Home").unwrap().id.clone();
        let work = first.config.registry.active.clone().unwrap();
        let mut edit = first.config.clone();
        edit.registry.rename(&work, "Office").unwrap();
        first.install_config(root, edit).unwrap();
        let mut edit = second.config.clone();
        let other = edit.registry.add(Gateway { mode: Mode::Remote, url: "https://lab.example".into(), ..Default::default() }).unwrap();
        second.install_config(root, edit).unwrap();
        assert_eq!(second.config.registry.get(&work).unwrap().label, "Office");
        first.adopt(root, &home).unwrap();
        let mut edit = second.config.clone();
        edit.registry.remove(&other).unwrap();
        second.install_config(root, edit).unwrap();
        let registry = State::load(root).config.registry;
        assert_eq!(registry.active.as_deref(), Some(home.as_str()));
        assert!(registry.get(&work).is_some());
        assert!(registry.get(&other).is_none());
        let mut stale = first.config.clone();
        stale.registry.add(Gateway { mode: Mode::Remote, url: "https://build.example".into(), ..Default::default() }).unwrap();
        let mut concurrent = second.config.clone();
        concurrent.registry.add(Gateway { mode: Mode::Remote, url: "https://build.example".into(), ..Default::default() }).unwrap();
        second.install_config(root, concurrent).unwrap();
        assert!(first.install_config(root, stale).is_err());
    }

    #[test]
    fn an_empty_previous_address_owns_no_token() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        save_token(root, "", "untouched").unwrap();
        move_credentials(root, &Registry::default(), None, " ", "https://new.example").unwrap();
        assert_eq!(saved_token(root, "").unwrap(), "untouched");
    }

    #[test]
    fn a_row_readded_after_a_removal_is_not_skipped_as_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut first = State::load(root);
        let home = first.config.registry.gateways.iter().find(|gateway| gateway.label == "Home").unwrap().id.clone();
        let mut config = first.config.clone();
        config.registry.remove(&home).unwrap();
        first.install_config(root, config).unwrap();
        // Another window reads the written file and saves that gateway again,
        // which reuses the id its row had before it was removed.
        let mut second = State::load(root);
        let mut config = second.config.clone();
        let again = config.registry.add(Gateway { label: "Home".into(), mode: Mode::Remote, url: "https://home.example".into(), ..Default::default() }).unwrap();
        assert_eq!(again, home, "the fixture reproduces the reused identity");
        second.install_config(root, config).unwrap();
        // The window that removed it saves an unrelated change: it must not skip
        // the row it no longer has a deletion for.
        let mut config = first.config.clone();
        let work = config.registry.active().unwrap().id.clone();
        config.registry.rename(&work, "Desk").unwrap();
        first.install_config(root, config).unwrap();
        let reloaded = State::load(root);
        assert!(reloaded.config.registry.get(&home).is_some(), "the re-added row survives another window's save");
        assert_eq!(reloaded.config.registry.gateways.len(), 2);
    }

    #[test]
    fn a_row_another_window_added_lands_without_breaking_the_duplicate_rule() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut first = State::load(root);
        let mut second = State::load(root);
        let mut config = first.config.clone();
        config.registry.add(Gateway { label: "Lab".into(), mode: Mode::Remote, url: "https://lab.example".into(), ..Default::default() }).unwrap();
        first.install_config(root, config).unwrap();
        // The second window edits its Work row to the same URL, which the merge
        // must not turn into two rows for one gateway.
        second.selected_mode = Mode::Remote;
        second.draft_url = "https://lab.example".into();
        save_token(root, "https://lab.example", "other-window").unwrap();
        second.token = "must-not-replace".into();
        assert!(second.save_selected(root).is_err());
        assert_eq!(saved_token(root, "https://lab.example").unwrap(), "other-window");
        let reloaded = State::load(root);
        let lab: Vec<_> = reloaded.config.registry.gateways.iter().filter(|gateway| gateway.url.contains("lab.example")).collect();
        assert_eq!(lab.len(), 1, "one row per gateway after the merge");
        assert_eq!(reloaded.config.registry.gateways.len(), 3);
        assert_eq!(reloaded.config.url, "https://work.example");
    }

    #[test]
    fn two_rows_with_one_label_arrive_as_two_names() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let mut first = State::load(root);
        let mut second = State::load(root);
        let mut config = first.config.clone();
        config.registry.add(Gateway { label: "Home".into(), mode: Mode::Remote, url: "https://other.example".into(), ..Default::default() }).unwrap();
        first.install_config(root, config).unwrap();
        second.install_config(root, second.config.clone()).unwrap();
        let reloaded = State::load(root);
        let mut labels: Vec<String> = reloaded.config.registry.gateways.iter().map(|gateway| gateway.label.clone()).collect();
        labels.sort();
        assert_eq!(labels, ["Home", "Home (2)", "Work"]);
    }

    #[test]
    fn a_case_only_edit_keeps_the_sign_in() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        save_token(root, "https://work.example", "sealed-session").unwrap();
        let mut state = State::load(root);
        state.selected_mode = Mode::Remote;
        state.draft_url = "https://WORK.example".into();
        state.save_selected(root).unwrap();
        assert_eq!(state.config.registry.active().unwrap().url, "https://WORK.example");
        assert_eq!(saved_token(root, "https://WORK.example").unwrap(), "sealed-session", "the token follows the text of the URL");
        assert_eq!(saved_token(root, "https://work.example").unwrap(), "");
    }

    #[test]
    fn a_rejected_edit_does_not_touch_the_row_it_collided_with() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        save_token(root, "https://home.example", "home-session").unwrap();
        let mut state = State::load(root);
        state.selected_mode = Mode::Remote;
        state.draft_url = "https://home.example".into();
        state.token = "typed-for-the-wrong-row".into();
        assert!(state.save_selected(root).is_err());
        assert_eq!(saved_token(root, "https://home.example").unwrap(), "home-session", "a refused save changes no credential");
        assert_eq!(state.token, "typed-for-the-wrong-row", "and keeps what the person typed");
    }

    #[test]
    fn a_new_token_retires_the_one_the_edit_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        save_token(root, "https://work.example", "old-session").unwrap();
        save_token(root, "https://work.example/mercury", "new-session").unwrap();
        move_token(root, "https://work.example", "https://work.example/mercury").unwrap();
        assert_eq!(saved_token(root, "https://work.example/mercury").unwrap(), "new-session", "the pasted token wins");
        assert_eq!(saved_token(root, "https://work.example").unwrap(), "", "and the replaced one does not stay behind");
    }

    #[test]
    fn a_hand_edited_selection_that_disagrees_with_the_active_row_follows_the_row() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        version_one_file(root);
        let state = State::load(root);
        let home = state.config.registry.gateways.iter().find(|gateway| gateway.label == "Home").unwrap().id.clone();
        // A file whose active row is Home while the live fields still say Work.
        let mut config = state.config.clone();
        config.registry.active = Some(home.clone());
        std::fs::write(root.join("connection.json"), serde_json::to_vec(&config).unwrap()).unwrap();
        let loaded = State::load(root);
        assert_eq!(loaded.config.url, "https://home.example");
        assert_eq!(loaded.config.registry.active.as_deref(), Some(home.as_str()));
    }
}

#[cfg(test)]
mod gateway_helper_tests {
    use super::super::*;

    fn ssh(host: &str) -> Ssh { Ssh { host: host.into(), ..Default::default() } }

    #[test]
    fn connection_status_and_disconnect_use_the_same_saved_origin() {
        use crate::remote::Route;
        let route = |stock_base| Route::Remote {
            origin: "https://socket.example".into(), stock_base, profile: None,
            token: String::new(), binding: "work".into(), tls_ca: None, tls_pin: None,
        };
        let stock = route(Some("https://dashboard.example".into()));
        assert!(saved_route_matches(&stock, " https://dashboard.example/ "));
        assert!(!saved_route_matches(&stock, "https://socket.example"));
        assert!(saved_route_matches(&route(None), "https://socket.example"));
        assert!(!saved_route_matches(&route(None), "https://dashboard.example"));
        assert!(!saved_route_matches(&Route::Local, ""));
    }

    #[test]
    fn a_row_reads_connected_only_when_its_own_gateway_is_live() {
        let remote = gateway_from_form("Work", Mode::Remote, "https://work.example", &Ssh::default(), "");
        assert!(row_connected(&remote, false, (Mode::Local, &Ssh::default()), true));
        assert!(!row_connected(&remote, false, (Mode::Local, &Ssh::default()), false));
        let builder = gateway_from_form("Box", Mode::Ssh, "", &ssh("box"), "");
        assert!(row_connected(&builder, true, (Mode::Ssh, &ssh("box")), false));
        assert!(!row_connected(&builder, false, (Mode::Ssh, &ssh("box")), false), "no tunnel is open");
        assert!(!row_connected(&builder, true, (Mode::Remote, &ssh("box")), false), "another kind is live");
        assert!(!row_connected(&builder, true, (Mode::Ssh, &ssh("other")), false), "another machine's tunnel");
        let local = gateway_from_form("This computer", Mode::Local, "", &Ssh::default(), "");
        assert!(!row_connected(&local, true, (Mode::Ssh, &Ssh::default()), true));
        let cloud = gateway_from_form("Cloud", Mode::Cloud, "", &Ssh::default(), "");
        assert!(!row_connected(&cloud, true, (Mode::Ssh, &Ssh::default()), true));
    }

    #[test]
    fn only_the_active_row_is_in_use() {
        assert!(row_in_use(Some("url:https://work.example"), "url:https://work.example"));
        assert!(!row_in_use(Some("url:https://work.example"), "url:https://home.example"));
        assert!(!row_in_use(None, "url:https://work.example"));
    }

    #[test]
    fn the_filter_shows_at_eight_rows_or_while_it_narrows() {
        assert!(!shows_gateway_search(7, ""));
        assert!(shows_gateway_search(8, ""));
        assert!(shows_gateway_search(3, "box"));
        assert!(shows_gateway_search(8, "   "), "a field that only holds spaces still needs clearing");
    }

    #[test]
    fn disconnect_acts_on_the_gateway_that_is_actually_live() {
        let boxed = gateway_from_form("Box", Mode::Ssh, "", &ssh("box"), "");
        assert_eq!(disconnect_action(&boxed, Mode::Ssh, &ssh("box")), Disconnect::Tunnel);
        assert_eq!(disconnect_action(&boxed, Mode::Local, &ssh("box")), Disconnect::NotConnected);
        assert_eq!(disconnect_action(&boxed, Mode::Ssh, &ssh("other")), Disconnect::NotConnected);
        let remote = gateway_from_form("Work", Mode::Remote, "https://work.example", &Ssh::default(), "");
        assert_eq!(disconnect_action(&remote, Mode::Remote, &Ssh::default()), Disconnect::Routes);
        assert_eq!(disconnect_action(&remote, Mode::Ssh, &ssh("box")), Disconnect::Routes);
        let local = gateway_from_form("This computer", Mode::Local, "", &Ssh::default(), "");
        assert_eq!(disconnect_action(&local, Mode::Local, &Ssh::default()), Disconnect::Routes);
    }

    #[test]
    fn the_row_saved_from_the_form_carries_every_field_the_person_typed() {
        let ssh = Ssh { host: "box".into(), user: "deploy".into(), port: "2222".into(), key: "~/.ssh/id".into(), hermes_path: "/opt/hermes".into(), profile: "work".into() };
        let row = gateway_from_form("  Builder  ", Mode::Ssh, "https://ignored.example", &ssh, "/tmp/ca.pem");
        assert_eq!(row.label, "Builder");
        assert_eq!(row.mode, Mode::Ssh);
        assert_eq!(row.url, "https://ignored.example");
        assert_eq!(row.ssh, ssh);
        assert_eq!(row.tls_ca, "/tmp/ca.pem");
        assert!(row.id.is_empty() && row.added == 0, "the registry assigns identity");
    }

    #[test]
    fn only_a_url_row_owns_a_token() {
        assert!(owns_token(&gateway_from_form("Work", Mode::Remote, "https://work.example", &Ssh::default(), "")));
        assert!(owns_token(&gateway_from_form("Cloud", Mode::Cloud, "", &Ssh::default(), "")));
        assert!(!owns_token(&gateway_from_form("Box", Mode::Ssh, "", &ssh("box"), "")));
        assert!(!owns_token(&gateway_from_form("This computer", Mode::Local, "", &Ssh::default(), "")));
    }

    #[test]
    fn a_token_is_stored_only_when_it_has_content() {
        assert!(!stores_token(""));
        assert!(!stores_token("  \n "));
        assert!(stores_token(" abc "));
        assert_eq!(next_revision(1), 2);
        assert_eq!(next_revision(u64::MAX), u64::MAX, "a wrap would let an old result overwrite a new one");
    }

    #[test]
    fn a_token_move_that_has_nothing_to_move_is_not_an_error_but_a_broken_file_is() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(move_token(root, "https://a.example", "https://b.example").is_ok(), "no token yet");
        std::fs::create_dir_all(token_path(root, "https://a.example")).unwrap();
        assert!(move_token(root, "https://a.example", "https://b.example").is_err(), "a directory where the token belongs is reported");
    }
}
