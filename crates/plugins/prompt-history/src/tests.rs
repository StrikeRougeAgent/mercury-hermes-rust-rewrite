use super::*;
use tempfile::tempdir;

fn list(root: &Path) -> Result<Vec<String>> {
    list_for(root, consent(root).unwrap_or_default())
}

fn add(root: &Path, text: &str) -> Result<bool> {
    add_for(root, consent(root).unwrap_or_default(), text)
}

#[test]
fn disabled_store_does_not_touch_history_and_every_opt_in_is_distinct() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    assert!(list(root).is_err());
    assert!(add(root, "never retained").is_err());
    assert_eq!(fs::read_dir(root)?.count(), 0);
    set_enabled(root, true)?;
    let first = consent(root).unwrap();
    assert!(add(root, "sent")?);
    let before = fs::read(root.join(HISTORY))?;
    set_enabled(root, false)?;
    assert!(list(root).is_err());
    assert!(add(root, "later").is_err());
    assert_eq!(fs::read(root.join(HISTORY))?, before);
    set_enabled(root, true)?;
    assert_ne!(consent(root), Some(first));
    assert!(list_for(root, first).is_err());
    assert!(add_for(root, first, "stale send").is_err());
    assert_eq!(list(root)?, ["sent"]);
    Ok(())
}

#[test]
fn reads_stock_multiline_entries_and_compacts_on_the_next_send() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    let path = root.join(HISTORY);
    fs::write(
        &path,
        "\n# 2026-01-01\n+one\n\n# date\r\n+two\r\n+\r\n++plus\r\n\n# date\n+one\n\n# date\n+password=omitted\n",
    )?;
    assert_eq!(list(root)?, ["one", "two\n\n+plus"]);
    assert!(add(root, "  two\n\n+plus  ")?);
    assert_eq!(list(root)?, ["two\n\n+plus", "one"]);
    assert!(!fs::read_to_string(path)?.contains("omitted"));
    Ok(())
}

#[test]
fn credentials_are_refused_before_the_first_write_and_on_import() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    for value in [
        "Authorization: Bearer aabbccdd00112233",
        "look at https://name:pass@example.test/api",
        "curl https://example.test/?access_token=private-value",
        "key sk-proj-0123456789abcdef0123456789",
        "run this\nAPI_KEY=example-value",
        "password=not-a-real-password",
        "Outline our next release password=sample-fixture",
        "check this API key: sample-fake-value",
        "Please test token=example-token",
        "run this with access_token=sample",
        "my password is example",
        "header: Bearer abcdefghij",
        "-----BEGIN PRIVATE KEY-----",
        r#"payload {"apiKey":"example"}"#,
        "please verify https://name:pass@example.test:8443/path",
    ] {
        assert!(!add(root, value)?, "credential case {value}");
        assert!(parse(&format!("# fixture\n+{}\n", value.replace('\n', "\n+"))).is_empty());
    }
    assert!(!root.join(HISTORY).exists());
    assert!(add(root, "Explain how to change my password")?);
    let saved = fs::read(root.join(HISTORY))?;
    assert!(!add(root, "secret=sample")?);
    assert_eq!(fs::read(root.join(HISTORY))?, saved);
    Ok(())
}

#[test]
fn bounds_apply_to_unicode_appends_legacy_files_count_and_serialized_bytes() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    let limit = "界".repeat(MAX_CHARS);
    assert!(add(root, &limit)?);
    assert!(add(root, &format!("{limit}界")).is_err());
    assert_eq!(list(root)?, [limit]);
    let mut records = String::new();
    for i in 0..=MAX_ENTRIES {
        records.push_str(&format!("# date\n+text {i}\n"));
    }
    let bounded = parse(&records);
    assert_eq!(bounded.len(), MAX_ENTRIES);
    assert_eq!(bounded.last().unwrap(), "text 1");
    let entries: Vec<_> = (0..MAX_ENTRIES)
        .map(|i| format!("{i}{}", "🍓".repeat(1800)))
        .collect();
    let encoded = encode(&entries);
    assert!(encoded.len() <= MAX_BYTES);
    assert!(encoded.starts_with(b"\n# Mercury\n"));
    let restored = parse(std::str::from_utf8(&encoded)?);
    assert!(!restored.is_empty() && restored.len() < entries.len());
    assert_eq!(restored, entries[..restored.len()]);
    let mut oversized = format!("# old\n+{}\n+partial\n", "x".repeat(MAX_BYTES));
    oversized.push_str("# next\n+complete\n");
    fs::write(root.join(HISTORY), oversized)?;
    assert_eq!(list(root)?, ["complete"]);
    Ok(())
}

#[test]
fn two_windows_and_two_owners_with_the_same_profile_name() -> Result<()> {
    let base = tempdir()?;
    let first = base.path().join("one").join("work");
    let other = base.path().join("two").join("work");
    for root in [&first, &other] {
        fs::create_dir_all(root)?;
        set_enabled(root, true)?;
    }
    std::thread::scope(|threads| {
        for prompt in ["first chat", "second chat"] {
            let owner = &first;
            threads.spawn(move || assert!(add(owner, prompt).unwrap()));
        }
    });
    let mut recalled = list(&first)?;
    recalled.sort();
    assert_eq!(recalled, ["first chat", "second chat"]);
    assert!(list(&other)?.is_empty());
    assert!(add(&other, "own conversation")?);
    assert_eq!(list(&other)?, ["own conversation"]);
    assert_eq!(list(&first)?.len(), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn owner_only_on_create_read_and_replacement_and_never_follow_links() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    let path = root.join(HISTORY);
    let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert!(add(root, "first")?);
    assert_eq!(mode(), 0o600);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    assert_eq!(list(root)?, ["first"]);
    assert_eq!(mode(), 0o600);
    assert!(add(root, "second")?);
    assert_eq!(mode(), 0o600);
    let original = root.join("separate");
    fs::rename(&path, &original)?;
    let contents = fs::read(&original)?;
    symlink(&original, &path)?;
    assert!(list(root).is_err());
    assert!(add(root, "blocked").is_err());
    fs::remove_file(&path)?;
    fs::hard_link(&original, &path)?;
    assert!(list(root).is_err());
    assert!(add(root, "blocked").is_err());
    assert_eq!(fs::read(original)?, contents);
    Ok(())
}
