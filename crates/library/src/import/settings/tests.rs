use super::*;
use crate::import::preview::tests::profile;

const CONFIG: &str = "\
model:
  default: fixture-model
  provider: fixture-cloud
fallback_providers: [one, two]
timezone: America/New_York
max_turns: 7
agent:
  max_turns: 40
approvals:
  mode: manual
  timeout: 120
checkpoints:
  enabled: true
  max_snapshots: 10
memory:
  memory_char_limit: 3000
display:
  personality: ''
tool_output:
  max_bytes: 100
prompt_caching:
  cache_ttl: 1h
security:
  redact_secrets: null
";

fn import(library: &Library, root: &Path) -> ProfileImportReport {
    let preview = preview_hermes_profile(root).unwrap();
    library.import_hermes_profile(root, &preview).unwrap()
}

fn find<'a>(items: &'a [PreviewItem], origin: &str) -> Option<&'a PreviewItem> {
    items.iter().find(|item| item.origin == origin)
}

#[test]
fn supported_settings_carry_over_and_mercury_keeps_its_own_choices() {
    let fixture = profile();
    fs::write(fixture.root.join("config.yaml"), CONFIG).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    // The operator already chose an approval timeout in Mercury.
    let change = serde_json::Map::from_iter([("approval_timeout".to_owned(), json!(60))]);
    ProfileSettings::update(library.root(), &change).unwrap();

    let report = import(&library, &fixture.root);
    let settings = ProfileSettings::load(library.root()).unwrap();
    assert_eq!(settings.timezone, "America/New_York");
    assert_eq!(
        settings.max_turns, 40,
        "agent.max_turns wins over the older top-level key"
    );
    assert_eq!(settings.approval_mode, "manual");
    assert_eq!(
        settings.approval_timeout, 60,
        "Mercury's own choice is kept"
    );
    assert!(settings.checkpoints_enabled);
    assert_eq!(settings.prompt_cache_ttl, "1h");
    assert_eq!(
        (
            settings.checkpoint_max_snapshots,
            settings.memory_char_limit
        ),
        (10, 3000)
    );
    assert_eq!(
        settings.personality, "default",
        "an empty personality is not a choice"
    );
    assert_eq!(
        settings.tool_output_bytes,
        ProfileSettings::default().tool_output_bytes,
        "an invalid value is refused"
    );

    let config =
        find(&report.pending, "hermes:file:config.yaml").expect("config.yaml needs a look");
    assert!(config.reason.contains("Applied timezone, max_turns, approval_mode, checkpoints_enabled, checkpoint_max_snapshots, memory_char_limit"), "{}", config.reason);
    assert!(
        config
            .reason
            .contains("Kept the Mercury profile's own approval_timeout"),
        "{}",
        config.reason
    );
    assert!(
        config.reason.contains("Not applied: tool_output_bytes ("),
        "{}",
        config.reason
    );
    assert!(
        !config.reason.contains("redact_secrets"),
        "a null setting is not a choice: {}",
        config.reason
    );
    let model = find(&report.pending, "hermes:setting:model").unwrap();
    assert_eq!(
        model.reason,
        "Hermes used fixture-model through fixture-cloud and 2 fallback providers. Sign-ins do not move, so choose the provider and model in Mercury and sign in there"
    );

    // A second import changes nothing and has nothing to apply.
    let again = import(&library, &fixture.root);
    assert_eq!(ProfileSettings::load(library.root()).unwrap(), settings);
    let config = find(&again.pending, "hermes:file:config.yaml").unwrap();
    assert!(!config.reason.contains("Applied"), "{}", config.reason);
}

#[test]
fn a_plain_config_is_applied_and_its_model_named() {
    let fixture = profile();
    fs::write(
        fixture.root.join("config.yaml"),
        "model: plain-model\nfallback_providers: [one]\ntimezone: Asia/Kolkata\n",
    )
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = import(&library, &fixture.root);
    let config = find(&report.copied, "hermes:file:config.yaml").expect("nothing needs a look");
    assert_eq!(config.reason, "Applied timezone");
    assert!(
        find(&report.pending, "hermes:setting:model")
            .unwrap()
            .reason
            .starts_with("Hermes used plain-model and 1 fallback provider. ")
    );

    let again = import(&library, &fixture.root);
    assert_eq!(
        find(&again.copied, "hermes:file:config.yaml")
            .unwrap()
            .reason,
        "Every supported setting already matches"
    );

    // A value Mercury refuses, with nothing else to apply, still needs a look.
    fs::write(
        fixture.root.join("config.yaml"),
        "tool_output:\n  max_lines: 0\n",
    )
    .unwrap();
    let refused = import(&library, &fixture.root);
    let config = find(&refused.pending, "hermes:file:config.yaml").unwrap();
    assert!(
        config
            .reason
            .starts_with("Not applied: tool_output_lines ("),
        "{}",
        config.reason
    );
}

#[test]
fn a_config_that_is_not_yaml_is_reported() {
    let fixture = profile();
    fs::write(fixture.root.join("config.yaml"), "model: [unclosed\n").unwrap();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = import(&library, &fixture.root);
    assert!(
        find(&report.pending, "hermes:file:config.yaml")
            .unwrap()
            .reason
            .starts_with("config.yaml is not valid YAML")
    );
    assert_eq!(
        ProfileSettings::load(library.root()).unwrap(),
        ProfileSettings::default()
    );
}
