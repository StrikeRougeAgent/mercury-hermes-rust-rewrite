use super::*;

#[test]
fn only_a_delivered_skill_page_is_recorded_as_a_read() {
    use managed_skills::{FileEdit, Operation, SkillAction, Store};
    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    let body = format!("---\nname: demo\ndescription: Example\n---\nShort line\n{}\n", "x".repeat(40));
    let proposal = store.propose(vec![Operation {
        name: "demo".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: body }],
    }]).unwrap();
    store.resolve(&proposal.id, &proposal.revision, true).unwrap();
    let settings = settings::ProfileSettings { tool_output_line_length: 32, ..Default::default() };
    let read = |offset: u64| {
        let args = json!({"name":"managed:demo","offset":offset,"limit":1});
        let mut value = merge_skills(profile.path(), "skill_view", &args, Err(anyhow::anyhow!("no local skill"))).unwrap();
        let read = skill_use(&mut value);
        let page = skill_page::bound_tool("skill_view", value.to_string(), &settings);
        let page = match read {
            Some(read) => record_delivered_skill_page(profile.path(), read, page).unwrap(),
            None => page,
        };
        serde_json::from_str::<Value>(&page).unwrap()
    };
    let reads = || store.learning_graph(&[], Some("demo"), 0, 100, 0, 8).unwrap()["skills"][0]["usage"]
        .as_array().map_or(0, |usage| usage.iter().filter_map(|row| row["read_count"].as_u64()).sum::<u64>());

    let refused = read(6);
    assert!(refused["error"].as_str().is_some_and(|error| error.contains("exceeds the configured output limit")), "{refused}");
    assert_eq!(reads(), 0, "a read that delivered no skill content is not a use");

    let accepted = read(5);
    assert_eq!(accepted["content"].as_str().map(str::trim_end), Some("5|Short line"), "{accepted}");
    assert!(accepted.get("_skill_revision").is_none() && accepted.get("_skill_id").is_none(), "metadata stays out of the page");
    assert_eq!(reads(), 1, "the delivered page is one read");

    let receipt = || {
        let mut page = merge_skills(profile.path(), "skill_view", &json!({"name":"managed:demo"}),
            Err(anyhow::anyhow!("no local skill"))).unwrap();
        skill_use(&mut page).unwrap()
    };
    for page in [
        json!({"lines_returned":0,"content":"No more lines"}),
        json!({"content":""}),
    ] {
        let page = page.to_string();
        assert_eq!(record_delivered_skill_page(profile.path(), receipt(), page.clone()).unwrap(), page);
    }
    assert_eq!(reads(), 1);

    let unavailable = profile.path().join("unavailable");
    std::fs::write(&unavailable, "not a directory").unwrap();
    let page = record_delivered_skill_page(&unavailable, receipt(), json!({"content":"Instructions"}).to_string()).unwrap();
    let failure: Value = serde_json::from_str(&page).unwrap();
    assert!(failure["error"].as_str().is_some_and(|error| !error.is_empty()));
    assert!(failure.get("content").is_none());
}

#[test]
fn an_approved_skill_is_read_by_its_plain_name() {
    use managed_skills::{FileEdit, Operation, SkillAction, Store};
    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    let propose = |name: &str| store.propose(vec![Operation {
        name: name.into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: format!("---\nname: {name}\ndescription: Example\n---\nInstructions\n") }],
    }]).unwrap();
    let approved = propose("meeting-notes");
    store.resolve(&approved.id, &approved.revision, true).unwrap();
    propose("pending-notes");
    let workspace = tempfile::tempdir().unwrap();
    let context = tools::Context::new(workspace.path()).unwrap();
    let view = |args: Value| merge_skills(profile.path(), "skill_view", &args, tools::invoke("skill_view", &args, &context));
    let plain = || json!({"name":"meeting-notes"});

    let mut page = view(plain()).unwrap();
    assert_eq!(page["id"], "managed:meeting-notes", "{page}");
    assert!(page["content"].as_str().unwrap().contains("Instructions"), "{page}");
    let revision = page["revision"].as_u64().unwrap().to_string();
    record_skill_read(profile.path(), &mut page).unwrap();
    let graph = store.learning_graph(&[], Some("meeting-notes"), 0, 100, 0, 8).unwrap();
    assert_eq!(graph["skills"][0]["usage"][0]["revision"], revision);
    assert_eq!(graph["skills"][0]["usage"][0]["read_count"], 1);
    assert!(view(json!({"name":"pending-notes"})).unwrap_err().is::<tools::WorkspaceSkillNotFound>());
    assert!(view(json!({"name":"catalog:fixture/meeting-notes"})).is_err());

    let write_workspace = |folder: &str| {
        let path = workspace.path().join(folder);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("SKILL.md"), "---\nname: meeting-notes\n---\nworkspace copy\n").unwrap();
    };
    write_workspace("skills/first");
    assert!(view(plain()).unwrap()["content"].as_str().unwrap().contains("workspace copy"));
    assert_eq!(view(json!({"name":"managed:meeting-notes"})).unwrap()["id"], "managed:meeting-notes");
    write_workspace("skills/second");
    assert!(view(plain()).unwrap_err().to_string().contains("Several skills have this name"));
    std::fs::remove_dir_all(workspace.path().join("skills")).unwrap();

    skill_catalog::put_documents(profile.path(), "fixture/", vec![
        ("fixture/meeting-notes".into(), "installed copy".into()),
    ]).unwrap();
    assert_eq!(view(plain()).unwrap()["content"], "installed copy");
    assert_eq!(view(json!({"name":"catalog:fixture/meeting-notes"})).unwrap()["content"], "installed copy");
    let error = view(json!({"name":"meeting-notes","file_path":"notes.md"})).unwrap_err();
    assert!(error.to_string().contains("supporting file"));
    skill_catalog::enable(profile.path(), "fixture/meeting-notes", false).unwrap();
    assert!(view(plain()).unwrap_err().to_string().contains("disabled or missing"));
}

#[test]
fn managed_view_records_the_served_revision() {
    use managed_skills::{FileEdit, Operation, SkillAction, Store};
    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    let proposal = store.propose(vec![Operation {
        name: "demo".into(), action: SkillAction::Create, expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: "---\nname: demo\ndescription: Example\n---\nInstructions\n".into() }],
    }]).unwrap();
    store.resolve(&proposal.id, &proposal.revision, true).unwrap();
    let args = json!({"name":"managed:demo"});
    let mut value = merge_skills(profile.path(), "skill_view", &args, Err(anyhow::anyhow!("no local skill"))).unwrap();
    let revision = value["revision"].as_u64().unwrap().to_string();
    let mut past_end = value.clone();
    past_end["lines_returned"] = json!(0);
    past_end["total_lines"] = json!(1);
    assert!(skill_use(&mut past_end).is_none());
    let mut empty = value.clone();
    empty["lines_returned"] = json!(0);
    empty["total_lines"] = json!(0);
    assert!(skill_use(&mut empty).is_some(), "an empty document still has a revision");
    record_skill_read(profile.path(), &mut value).unwrap();
    let graph = store.learning_graph(&[], Some("demo"), 0, 100, 0, 8).unwrap();
    let usage = graph["skills"][0]["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["revision"], revision);
    assert_eq!(usage[0]["read_count"], 1);
    let missing = json!({"name":"managed:missing"});
    assert!(merge_skills(profile.path(), "skill_view", &missing, Err(anyhow::anyhow!("no local skill"))).is_err());
}

#[test]
fn workspace_reads_are_fingerprinted_and_failed_reads_do_not_count() {
    let profile = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let skill_dir = workspace.path().join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let path = skill_dir.join("SKILL.md");
    std::fs::write(&path, "---\nname: demo\n---\nfirst\n").unwrap();
    let context = tools::Context::new(workspace.path()).unwrap();
    let args = json!({"name":"demo"});
    let read = || merge_skills(profile.path(), "skill_view", &args, tools::invoke("skill_view", &args, &context));
    let mut value = read().unwrap();
    record_skill_read(profile.path(), &mut value).unwrap();
    assert!(value.get("_skill_revision").is_none());
    std::fs::write(&path, "---\nname: demo\n---\nsecond\n").unwrap();
    let mut value = read().unwrap();
    record_skill_read(profile.path(), &mut value).unwrap();
    let missing = json!({"name":"missing"});
    let error = merge_skills(
        profile.path(), "skill_view", &missing, tools::invoke("skill_view", &missing, &context),
    ).unwrap_err();
    assert_eq!(error.to_string(), "Skill not found in the workspace. Use skills_list to discover available skill IDs");
    let graph = managed_skills::Store::new(profile.path()).learning_graph(&[], None, 0, 100, 0, 8).unwrap();
    let skills = graph["skills"].as_array().unwrap();
    let observed = skills.iter().find(|skill| skill["source"] == "external").unwrap();
    assert_eq!(observed["usage"].as_array().unwrap().len(), 2);
}
#[test]
fn messages_have_images_detects_prior_user_and_tool_images() {
    let text_only = vec![json!({"role":"user","content":"hello"})];
    assert!(!messages_have_images(&text_only));
    let user_img = vec![
        json!({"role":"user","content":[{"type":"text","text":"look"},{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]}),
        json!({"role":"user","content":"follow-up text"}),
    ];
    assert!(messages_have_images(&user_img));
    let tool_img = vec![
        json!({"role":"tool","tool_call_id":"c1","content":"see media","tool_media":{"parts":[{"type":"media","mime":"image/png","data":"AA=="}]}}),
    ];
    assert!(messages_have_images(&tool_img));
}
