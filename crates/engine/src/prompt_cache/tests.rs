use super::*;
use crate::usage::Usage;

fn record(at_ms: i64, cache_ttl: Option<Tier>) -> Record {
    Record {
        at_ms,
        turn: 0,
        model: "m".into(),
        route: "r".into(),
        cache_ttl,
        usage: Usage::default(),
    }
}

#[test]
fn auto_moves_a_chat_to_one_hour_only_after_a_pause_past_five_minutes_and_keeps_it() {
    let now = 10 * 60 * 1000;
    let choose = |earlier: &[Record], machine: bool| Tier::choose("auto", machine, earlier, now);
    assert_eq!(
        choose(&[], false),
        Tier::FiveMinutes,
        "a new chat starts on five minutes"
    );
    assert_eq!(choose(&[record(i64::MIN, None)], false), Tier::OneHour);
    assert_eq!(choose(&[record(i64::MAX, None)], false), Tier::FiveMinutes);
    let recent = record(now - UPGRADE_AFTER_MS, Some(Tier::FiveMinutes));
    assert_eq!(
        choose(std::slice::from_ref(&recent), false),
        Tier::FiveMinutes,
        "exactly five minutes is not a pause past it"
    );
    let paused = record(now - UPGRADE_AFTER_MS - 1, Some(Tier::FiveMinutes));
    assert_eq!(choose(std::slice::from_ref(&paused), false), Tier::OneHour);
    assert_eq!(
        choose(std::slice::from_ref(&paused), true),
        Tier::FiveMinutes,
        "routines and delegated agents stay on five minutes"
    );
    let kept = [record(0, Some(Tier::OneHour)), recent.clone()];
    assert_eq!(
        choose(&kept, false),
        Tier::OneHour,
        "the move is kept once made"
    );
    assert_eq!(
        choose(&[record(0, None), recent], false),
        Tier::FiveMinutes,
        "an unmarked request is no move"
    );
}

#[test]
fn a_pinned_tier_applies_everywhere_and_the_marks_say_it() {
    let paused = [record(0, None)];
    for machine in [false, true] {
        assert_eq!(
            Tier::choose("5m", machine, &paused, i64::MAX),
            Tier::FiveMinutes
        );
        assert_eq!(Tier::choose("1h", machine, &[], 0), Tier::OneHour);
    }
    assert_eq!(Tier::FiveMinutes.mark(), json!({"type":"ephemeral"}));
    assert_eq!(Tier::OneHour.mark(), json!({"type":"ephemeral","ttl":"1h"}));
    assert_eq!(serde_json::to_value(Tier::OneHour).unwrap(), json!("1h"));
}

#[test]
fn a_four_minute_gap_is_no_pause_and_a_six_minute_gap_is() {
    let now = 60 * 60 * 1000;
    let after = |gap_ms: i64| Tier::choose("auto", false, &[record(now - gap_ms, None)], now);
    assert_eq!(after(4 * 60 * 1000), Tier::FiveMinutes);
    assert_eq!(after(6 * 60 * 1000), Tier::OneHour);
}
