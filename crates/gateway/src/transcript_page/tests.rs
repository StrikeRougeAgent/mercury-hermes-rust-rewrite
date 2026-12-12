use super::*;
use serde_json::json;

fn rows(turn: &str, from: usize, to: usize) -> Vec<Value> {
    (from..to)
        .map(|index| json!({"row_id": index + 1, "message_id": format!("{turn}-row-{index}")}))
        .collect()
}

const CHAT: Scope<'static> = Scope {
    profile: "default",
    session: "chat",
    view: View::Display,
};

fn latest(limit: usize, before_cursor: Option<&str>) -> Request<'_> {
    Request {
        latest: true,
        limit,
        offset: 0,
        before_cursor,
    }
}

#[test]
fn backward_pages_cover_every_row_once_while_new_rows_arrive() {
    let mut messages = rows("t", 0, 10);
    let newest = window(&messages, CHAT, latest(4, None)).unwrap();
    assert_eq!((newest.start, newest.end, newest.has_more), (6, 10, true));
    messages.extend(rows("t", 10, 13));
    let cursor = newest.next_cursor.unwrap();
    let middle = window(&messages, CHAT, latest(4, Some(&cursor))).unwrap();
    assert_eq!((middle.start, middle.end, middle.has_more), (2, 6, true));
    let cursor = middle.next_cursor.unwrap();
    let oldest = window(&messages, CHAT, latest(4, Some(&cursor))).unwrap();
    assert_eq!(
        oldest,
        Window {
            start: 0,
            end: 2,
            has_more: false,
            next_cursor: None
        }
    );
}

#[test]
fn a_cursor_is_refused_by_another_profile_chat_view_or_a_rewritten_turn() {
    let messages = rows("t", 0, 6);
    let cursor = window(&messages, CHAT, latest(2, None))
        .unwrap()
        .next_cursor
        .unwrap();
    let elsewhere = [
        Scope {
            profile: "work",
            ..CHAT
        },
        Scope {
            session: "branch",
            ..CHAT
        },
    ];
    for scope in elsewhere {
        assert_eq!(
            window(&messages, scope, latest(2, Some(&cursor))),
            Err("before_cursor belongs to a different chat")
        );
    }
    let active = Scope {
        view: View::Active,
        ..CHAT
    };
    assert_eq!(
        window(&messages, active, latest(2, Some(&cursor))),
        Err("before_cursor was made for a different transcript view")
    );
    let mut rewritten = rows("t", 0, 4);
    rewritten.extend(rows("retry", 4, 6));
    assert_eq!(
        window(&rewritten, CHAT, latest(2, Some(&cursor))),
        Err("before_cursor no longer matches this transcript")
    );
    assert_eq!(
        window(&rows("t", 0, 4), CHAT, latest(2, Some(&cursor))),
        Err("before_cursor no longer matches this transcript"),
        "a transcript cut short no longer holds the row"
    );
    for text in ["", "not-a-cursor", &URL_SAFE_NO_PAD.encode("{}")] {
        assert_eq!(
            window(&messages, CHAT, latest(2, Some(text))),
            Err("before_cursor is not a transcript cursor")
        );
    }
}

#[test]
fn a_cursor_naming_row_zero_or_another_version_is_refused() {
    let messages = rows("t", 0, 3);
    let forged = |v: u8, row: u64| {
        Cursor {
            v,
            row,
            ..Cursor::at(CHAT, &messages[0]).unwrap()
        }
        .encode()
    };
    assert_eq!(
        window(&messages, CHAT, latest(2, Some(&forged(1, 1)))).map(|page| page.end),
        Ok(0)
    );
    assert_eq!(
        window(&messages, CHAT, latest(2, Some(&forged(1, 0)))),
        Err("before_cursor no longer matches this transcript")
    );
    assert_eq!(
        window(&messages, CHAT, latest(2, Some(&forged(2, 1)))),
        Err("before_cursor is not a transcript cursor")
    );
}

#[test]
fn a_cursor_needs_a_latest_read_without_an_offset() {
    let messages = rows("t", 0, 6);
    let cursor = window(&messages, CHAT, latest(2, None))
        .unwrap()
        .next_cursor
        .unwrap();
    let oldest = Request {
        latest: false,
        ..latest(2, Some(&cursor))
    };
    assert_eq!(
        window(&messages, CHAT, oldest),
        Err("before_cursor pages backward and needs order=latest")
    );
    let offset = Request {
        offset: 1,
        ..latest(2, Some(&cursor))
    };
    assert_eq!(
        window(&messages, CHAT, offset),
        Err("before_cursor is incompatible with offset")
    );
}

#[test]
fn offset_reads_still_page_and_say_whether_rows_remain() {
    let messages = rows("t", 0, 6);
    let forward = |offset, limit| {
        window(
            &messages,
            CHAT,
            Request {
                latest: false,
                limit,
                offset,
                before_cursor: None,
            },
        )
        .unwrap()
    };
    assert_eq!(
        forward(2, 3),
        Window {
            start: 2,
            end: 5,
            has_more: true,
            next_cursor: None
        }
    );
    assert!(!forward(3, 3).has_more);
    let skipped = Request {
        offset: 2,
        ..latest(2, None)
    };
    let page = window(&messages, CHAT, skipped).unwrap();
    assert_eq!((page.start, page.end, page.has_more), (2, 4, true));
    let cursor = page.next_cursor.unwrap();
    assert_eq!(
        window(&messages, CHAT, latest(5, Some(&cursor))).map(|page| (page.start, page.end)),
        Ok((0, 2))
    );
    let empty = window(&messages, CHAT, latest(0, None)).unwrap();
    assert_eq!((empty.has_more, empty.next_cursor), (true, None));
}
