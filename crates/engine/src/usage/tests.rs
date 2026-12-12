use super::*;
use serde_json::json;

fn record(turn: usize, input: u64, cache_read: u64) -> Record {
    Record {
        at_ms: 1_000 + turn as i64,
        turn,
        model: "fixture-model".into(),
        route: "fixture".into(),
        cache_ttl: None,
        usage: Usage {
            input,
            output: 5,
            cache_read,
            cache_write: 0,
        },
    }
}

#[test]
fn each_wire_reports_uncached_cached_and_written_prompt_tokens_apart() {
    let chat = json!({"prompt_tokens":100,"completion_tokens":7,
        "prompt_tokens_details":{"cached_tokens":60,"cache_write_tokens":10}});
    assert_eq!(
        Usage::chat(&chat),
        Some(Usage {
            input: 30,
            output: 7,
            cache_read: 60,
            cache_write: 10
        })
    );
    assert_eq!(
        Usage::chat(&json!({"completion_tokens":7})),
        None,
        "no prompt count is no usage"
    );

    let responses =
        json!({"input_tokens":80,"output_tokens":9,"input_tokens_details":{"cached_tokens":50}});
    assert_eq!(
        Usage::responses(&responses),
        Some(Usage {
            input: 30,
            output: 9,
            cache_read: 50,
            cache_write: 0
        })
    );
    assert_eq!(Usage::responses(&json!({"output_tokens":9})), None);

    let mut anthropic = Usage::default();
    anthropic.update_anthropic(&json!({"input_tokens":4,"output_tokens":1,
        "cache_read_input_tokens":900,"cache_creation_input_tokens":96}));
    anthropic.update_anthropic(&json!({"output_tokens":42}));
    assert_eq!(
        anthropic,
        Usage {
            input: 4,
            output: 42,
            cache_read: 900,
            cache_write: 96
        }
    );
    assert_eq!(anthropic.prompt(), 1_000);
    assert_eq!(anthropic.cache_hit_percent(), Some(90));
    assert_eq!(
        Usage {
            input: 10,
            ..Usage::default()
        }
        .cache_hit_percent(),
        None,
        "no reads, no figure"
    );
}

#[test]
fn the_ledger_keeps_each_request_and_drops_only_a_line_cut_off_mid_write() {
    let directory = tempfile::tempdir().unwrap();
    assert!(read(directory.path()).unwrap().is_empty());
    let (first, mut second) = (record(0, 100, 0), record(1, 10, 90));
    second.usage.cache_write = 7;
    append(directory.path(), &first).unwrap();
    append(directory.path(), &second).unwrap();
    assert_eq!(
        read(directory.path()).unwrap(),
        [first.clone(), second.clone()]
    );
    assert_eq!(
        total(&[first.clone(), second.clone()]),
        Usage {
            input: 110,
            output: 10,
            cache_read: 90,
            cache_write: 7
        }
    );

    let ledger = directory.path().join(LEDGER);
    let mut file = fs::OpenOptions::new().append(true).open(&ledger).unwrap();
    file.write_all(br#"{"at_ms":3,"turn":2,"mod"#).unwrap();
    assert_eq!(read(directory.path()).unwrap(), [first.clone(), second]);

    fs::write(
        &ledger,
        format!("{}\nnot a record\n", serde_json::to_string(&first).unwrap()),
    )
    .unwrap();
    assert!(
        read(directory.path())
            .unwrap_err()
            .to_string()
            .contains("damaged")
    );
}

#[test]
fn a_new_request_replaces_only_the_incomplete_tail_even_inside_a_utf8_character() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join(LEDGER);
    let (first, next) = (record(0, 100, 0), record(1, 10, 90));
    fs::write(&ledger, b"{\"model\":\"\xc3").unwrap();
    assert!(read(dir.path()).unwrap().is_empty());
    append(dir.path(), &first).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&ledger)
        .unwrap()
        .write_all(b"{\"turn\":1")
        .unwrap();
    append(dir.path(), &next).unwrap();
    assert_eq!(read(dir.path()).unwrap(), [first, next]);
}

#[test]
fn large_counts_do_not_overflow_usage_totals_or_hit_rates() {
    let mut usage = Usage::chat(
        &json!({"prompt_tokens":u64::MAX, "completion_tokens":u64::MAX,
        "prompt_tokens_details":{"cached_tokens":u64::MAX, "cache_write_tokens":u64::MAX}}),
    )
    .unwrap();
    assert_eq!(usage.input, 0);
    assert_eq!(usage.prompt(), u64::MAX);
    assert_eq!(usage.cache_hit_percent(), Some(50));
    usage.add(&Usage {
        input: u64::MAX,
        output: 1,
        cache_read: 1,
        cache_write: 1,
    });
    usage.add(&Usage {
        input: 1,
        ..Default::default()
    });
    assert_eq!(
        usage,
        Usage {
            input: u64::MAX,
            output: u64::MAX,
            cache_read: u64::MAX,
            cache_write: u64::MAX
        }
    );
    assert_eq!(usage.cache_hit_percent(), Some(33));
}

#[test]
fn a_ledger_that_cannot_be_read_is_an_error_not_an_empty_history() {
    let directory = tempfile::tempdir().unwrap();
    // On Unix opening a directory succeeds. Exercise a failure at open on every platform.
    let invalid = directory.path().join("invalid\0path");
    let error = read(&invalid).unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::InvalidInput
    );
    fs::create_dir(directory.path().join(LEDGER)).unwrap();
    assert!(
        read(directory.path())
            .unwrap_err()
            .to_string()
            .contains("Could not read token usage")
    );
}
