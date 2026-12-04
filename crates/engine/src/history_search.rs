//! Derived full-text index of the visible native transcript.
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
}
impl Role {
    fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Query {
    pub text: String,
    pub roles: Vec<Role>,
    pub limit: usize,
    pub offset: usize,
}
impl Query {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.text.len() <= 512, "Search text is too long");
        ensure!(!terms(&self.text).is_empty(), "Enter search text");
        ensure!((1..=100).contains(&self.limit), "Invalid search limit");
        ensure!((1..=3).contains(&self.roles.len()), "Invalid search roles");
        ensure!(self.offset <= 10_000, "Invalid search offset");
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Match {
    pub session_id: String,
    pub turn_index: usize,
    pub message_index: usize,
    pub role: Role,
    pub snippet: String,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Page {
    pub hits: Vec<Match>,
    pub next_offset: Option<usize>,
}

// JSON is guarded before any JSON function sees it, so one damaged row does not prevent
// opening the profile. The same view feeds migration, triggers and rebuild.
const SCHEMA: &str = r#"
CREATE TABLE search_messages (
  id INTEGER PRIMARY KEY, conversation TEXT NOT NULL, turn_index INTEGER NOT NULL,
  message_index INTEGER NOT NULL, role TEXT NOT NULL, body TEXT NOT NULL,
  FOREIGN KEY (conversation, turn_index) REFERENCES turns(conversation, position) ON DELETE CASCADE,
  UNIQUE(conversation, turn_index, message_index)
);
CREATE VIRTUAL TABLE search_fts USING fts5(body, content='search_messages', content_rowid='id');
INSERT INTO search_fts(search_fts, rank) VALUES ('secure-delete', 1);
CREATE TRIGGER search_messages_insert AFTER INSERT ON search_messages BEGIN
  INSERT INTO search_fts(rowid, body) VALUES (new.id, new.body);
END;
CREATE TRIGGER search_messages_delete AFTER DELETE ON search_messages BEGIN
  INSERT INTO search_fts(search_fts, rowid, body) VALUES ('delete', old.id, old.body);
END;
CREATE VIEW search_projection AS
SELECT conversation, position AS turn_index, 0 AS message_index, 'user' AS role,
       json_extract(CASE WHEN json_valid(body) THEN body ELSE '{}' END, '$.prompt') AS body
FROM turns WHERE json_type(CASE WHEN json_valid(body) THEN body ELSE '{}' END, '$.prompt') = 'text'
UNION ALL
SELECT t.conversation, t.position, CAST(e.key AS INTEGER) + 1,
       json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role'),
       CASE json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role') WHEN 'tool' THEN json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.result') ELSE json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.text') END
FROM turns t, json_each(CASE WHEN json_valid(t.body) AND json_type(t.body, '$.entries') = 'array' THEN t.body ELSE '{"entries":[]}' END, '$.entries') e
WHERE e.type = 'object' AND json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role') IN ('user','assistant','tool')
  AND json_type(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, CASE json_extract(CASE WHEN e.type = 'object' THEN e.value ELSE '{}' END, '$.role') WHEN 'tool' THEN '$.result' ELSE '$.text' END) = 'text';
CREATE TRIGGER search_turn_insert AFTER INSERT ON turns BEGIN
 INSERT INTO search_messages(conversation, turn_index, message_index, role, body)
 SELECT conversation, turn_index, message_index, role, body FROM search_projection
 WHERE conversation = new.conversation AND turn_index = new.position;
END;
CREATE TRIGGER search_turn_update AFTER UPDATE OF body ON turns BEGIN
 DELETE FROM search_messages WHERE conversation = old.conversation AND turn_index = old.position;
 INSERT INTO search_messages(conversation, turn_index, message_index, role, body)
 SELECT conversation, turn_index, message_index, role, body FROM search_projection
 WHERE conversation = new.conversation AND turn_index = new.position;
END;
INSERT INTO search_messages(conversation, turn_index, message_index, role, body)
 SELECT conversation, turn_index, message_index, role, body FROM search_projection;
"#;

pub(crate) fn install(db: &mut Connection) -> Result<()> {
    crate::db::ensure_extension(db, "search_messages", SCHEMA)
}
fn terms(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|s| !s.is_empty())
        .map(|s| format!("\"{}\"", s.replace('"', "\"\"")))
        .collect()
}
fn ids(session_ids: &[String]) -> Result<String> {
    for id in session_ids {
        ensure!(
            !id.is_empty()
                && id.len() <= 128
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "Invalid session identity"
        );
    }
    Ok(serde_json::to_string(
        &session_ids
            .iter()
            .map(|s| format!("sessions/{s}"))
            .collect::<Vec<_>>(),
    )?)
}

pub fn search(root: &Path, session_ids: &[String], query: &Query) -> Result<Page> {
    query.validate()?;
    let allowed = ids(session_ids)?;
    crate::history::migrate_search_legacy(root, session_ids)?;
    let Some(db) = crate::db::open_existing(root)? else {
        return Ok(Page {
            hits: vec![],
            next_offset: None,
        });
    };
    let roles = query.roles.clone();
    let roles = serde_json::to_string(&roles.iter().map(|r| r.name()).collect::<Vec<_>>())?;
    let mut statement = db.prepare("SELECT m.conversation, m.turn_index, m.message_index, m.role, substr(snippet(search_fts, 0, '', '', '…', 16), 1, 240) FROM search_fts JOIN search_messages m ON m.id = search_fts.rowid JOIN json_each(?2) allowed ON allowed.value = m.conversation WHERE search_fts MATCH ?1 AND m.role IN (SELECT value FROM json_each(?3)) ORDER BY CAST(allowed.key AS INTEGER), m.turn_index DESC, m.message_index ASC LIMIT ?4 OFFSET ?5")?;
    let mut hits = statement
        .query_map(
            params![
                terms(&query.text).join(" AND "),
                allowed,
                roles,
                (query.limit + 1) as i64,
                query.offset as i64
            ],
            |r| {
                let id: String = r.get(0)?;
                let role: String = r.get(3)?;
                let index = |column| -> rusqlite::Result<usize> {
                    let value: i64 = r.get(column)?;
                    usize::try_from(value)
                        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
                };
                Ok(Match {
                    session_id: id.strip_prefix("sessions/").unwrap_or(&id).to_owned(),
                    turn_index: index(1)?,
                    message_index: index(2)?,
                    role: match role.as_str() {
                        "user" => Role::User,
                        "assistant" => Role::Assistant,
                        _ => Role::Tool,
                    },
                    snippet: r.get(4)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next_offset = if hits.len() > query.limit {
        hits.pop();
        (query.offset + query.limit <= 10_000).then_some(query.offset + query.limit)
    } else {
        None
    };
    Ok(Page { hits, next_offset })
}

pub fn rebuild(root: &Path, session_ids: &[String]) -> Result<usize> {
    let allowed = ids(session_ids)?;
    crate::history::migrate_search_legacy(root, session_ids)?;
    let mut db = crate::db::open(root)?;
    let tx = crate::db::writing(&mut db)?;
    // A damaged FTS posting cannot safely process ordinary external-content deletes.
    // Suspend the delete trigger while replacing the source, then rebuild the FTS index.
    tx.execute_batch("DROP TRIGGER search_messages_delete; DROP TRIGGER search_messages_insert; DELETE FROM search_messages;")?;
    tx.execute("INSERT INTO search_messages(conversation, turn_index, message_index, role, body) SELECT conversation, turn_index, message_index, role, body FROM search_projection", [])?;
    tx.execute_batch(
        "INSERT INTO search_fts(search_fts) VALUES ('rebuild');
        CREATE TRIGGER search_messages_insert AFTER INSERT ON search_messages BEGIN
          INSERT INTO search_fts(rowid, body) VALUES (new.id, new.body);
        END;
        CREATE TRIGGER search_messages_delete AFTER DELETE ON search_messages BEGIN
          INSERT INTO search_fts(search_fts, rowid, body) VALUES ('delete', old.id, old.body);
        END;",
    )?;
    let count: i64 = tx.query_row("SELECT count(*) FROM search_messages WHERE conversation IN (SELECT value FROM json_each(?1))", [allowed], |r| r.get(0))?;
    tx.commit()?;
    Ok(usize::try_from(count)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Entry, History, Status, Turn};

    #[test]
    fn backfills_index_for_a_version_two_profile_without_search() {
        let root = tempfile::tempdir().unwrap();
        let db = crate::db::open(root.path()).unwrap();
        db.execute_batch(
            "DROP TRIGGER search_turn_insert;
             DROP TRIGGER search_turn_update;
             DROP VIEW search_projection;
             DROP TABLE search_fts;
             DROP TABLE search_messages;
             PRAGMA user_version = 2;
             INSERT INTO conversations (id, format) VALUES ('sessions/example', 1);
             INSERT INTO turns VALUES ('sessions/example', 0, '{\"prompt\":\"migration beacon\"}');",
        )
        .unwrap();
        drop(db);

        let ids = vec!["example".to_owned()];
        let expected = search(root.path(), &ids, &query("beacon")).unwrap();
        assert_eq!(expected.hits.len(), 1);
        assert_eq!(search(root.path(), &ids, &query("beacon")).unwrap(), expected);
    }
    fn query(text: &str) -> Query {
        Query {
            text: text.into(),
            roles: vec![Role::User, Role::Assistant],
            limit: 20,
            offset: 0,
        }
    }
    #[test]
    fn writes_rebuild_rewind_and_delete_keep_the_index_in_step() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions").join("a");
        std::fs::create_dir_all(&dir).unwrap();
        let (store, mut history) = crate::history::Store::open(&dir).unwrap();
        history.turns.push(Turn {
            prompt: "alpha beacon".into(),
            context: "secret-context".into(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![
                Entry::Assistant {
                    text: "alpha reply".into(),
                    calls: vec![],
                    continuation: None,
                },
                Entry::Tool {
                    id: "t".into(),
                    name: "tool".into(),
                    approved: true,
                    result: "tool beacon".into(),
                    content: None,
                },
            ],
            status: Status::Complete,
        });
        store.save(&history).unwrap();
        let ids = vec!["a".into()];
        let before = search(root.path(), &ids, &query("alpha")).unwrap();
        assert_eq!(before.hits.len(), 2);
        assert!(
            search(root.path(), &ids, &query("secret-context"))
                .unwrap()
                .hits
                .is_empty()
        );
        let mut tool = query("beacon");
        tool.roles = vec![Role::Tool];
        assert_eq!(
            search(root.path(), &ids, &tool).unwrap().hits[0].message_index,
            2
        );
        rebuild(root.path(), &ids).unwrap();
        assert_eq!(before, search(root.path(), &ids, &query("alpha")).unwrap());
        history.turns.push(Turn {
            prompt: "removedmarker".into(),
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Complete,
        });
        store.save(&history).unwrap();
        assert_eq!(
            search(root.path(), &ids, &query("removedmarker"))
                .unwrap()
                .hits
                .len(),
            1
        );
        history.rewind(1);
        store.save(&history).unwrap();
        assert!(
            search(root.path(), &ids, &query("removedmarker"))
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            search(root.path(), &ids, &query("alpha"))
                .unwrap()
                .hits
                .len(),
            2
        );
        drop(store);
        crate::delete_conversation(&dir).unwrap();
        assert!(
            search(root.path(), &ids, &query("alpha"))
                .unwrap()
                .hits
                .is_empty()
        );
    }
    #[test]
    fn malformed_old_turn_does_not_prevent_migration() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join(crate::db::FILE)).unwrap();
        db.execute_batch("CREATE TABLE conversations(id TEXT PRIMARY KEY, format INTEGER, summary TEXT, authority TEXT); CREATE TABLE turns(conversation TEXT, position INTEGER, body TEXT, PRIMARY KEY(conversation,position)); CREATE TABLE receipts(conversation TEXT,position INTEGER,body TEXT,PRIMARY KEY(conversation,position)); CREATE TABLE documents(name TEXT PRIMARY KEY,revision INTEGER,body TEXT); CREATE TABLE records(document TEXT,kind TEXT,id TEXT,position INTEGER,body TEXT,PRIMARY KEY(document,kind,id)); INSERT INTO turns VALUES('sessions/a',0,'broken'); PRAGMA user_version=1;").unwrap();
        drop(db);
        assert!(
            search(root.path(), &["a".into()], &query("word"))
                .unwrap()
                .hits
                .is_empty()
        );
    }
    #[test]
    fn snippets_literal_search_legacy_and_repair() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions").join("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let mut history = History::default();
        history.turns.push(Turn {
            prompt: format!("{} hiddenneedle punctuation", "prefix ".repeat(100)),
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Complete,
        });
        std::fs::write(
            dir.join("conversation.json"),
            serde_json::to_vec(&history).unwrap(),
        )
        .unwrap();
        let ids = vec!["legacy".into()];
        let page = search(root.path(), &ids, &query("hiddenneedle, punctuation!")).unwrap();
        assert_eq!(page.hits.len(), 1);
        assert!(page.hits[0].snippet.contains("hiddenneedle"));
        assert!(page.hits[0].snippet.len() <= 240);
        assert!(dir.join("conversation.json.before-sqlite").exists());
        let db = crate::db::open(root.path()).unwrap();
        let (rowid, body): (i64, String) = db
            .query_row("SELECT id, body FROM search_messages", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        db.execute(
            "INSERT INTO search_fts(search_fts, rowid, body) VALUES ('delete', ?1, ?2)",
            params![rowid, body],
        )
        .unwrap();
        drop(db);
        assert!(
            search(root.path(), &ids, &query("hiddenneedle"))
                .unwrap()
                .hits
                .is_empty()
        );
        rebuild(root.path(), &ids).unwrap();
        assert_eq!(
            search(root.path(), &ids, &query("hiddenneedle"))
                .unwrap()
                .hits
                .len(),
            1
        );
    }

    #[test]
    fn valid_v1_turn_is_backfilled() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join(crate::db::FILE)).unwrap();
        db.execute_batch("CREATE TABLE conversations(id TEXT PRIMARY KEY, format INTEGER, summary TEXT, authority TEXT); CREATE TABLE turns(conversation TEXT, position INTEGER, body TEXT, PRIMARY KEY(conversation,position)); CREATE TABLE receipts(conversation TEXT,position INTEGER,body TEXT,PRIMARY KEY(conversation,position)); CREATE TABLE documents(name TEXT PRIMARY KEY,revision INTEGER,body TEXT); CREATE TABLE records(document TEXT,kind TEXT,id TEXT,position INTEGER,body TEXT,PRIMARY KEY(document,kind,id)); PRAGMA user_version=1;").unwrap();
        db.execute(
            "INSERT INTO turns VALUES ('sessions/a', 0, ?1)",
            [r#"{"prompt":"vintage comet","entries":["bad",42,null]}"#],
        )
        .unwrap();
        drop(db);
        assert_eq!(
            search(root.path(), &["a".into()], &query("vintage comet"))
                .unwrap()
                .hits
                .len(),
            1
        );
    }
    #[test]
    fn eligible_order_and_positions_determine_order() {
        let root = tempfile::tempdir().unwrap();
        for id in ["first", "second", "excluded"] {
            let dir = root.path().join("sessions").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let mut history = History::default();
            for text in ["common older", "common newer"] {
                history.turns.push(Turn {
                    prompt: text.into(),
                    context: String::new(),
                    model: "m".into(),
                    attachments: vec![],
                    entries: vec![],
                    status: Status::Complete,
                });
            }
            crate::create_conversation(&dir, &history).unwrap();
        }
        let ids = vec!["second".into(), "first".into()];
        let page = search(root.path(), &ids, &query("common")).unwrap();
        let positions: Vec<_> = page
            .hits
            .iter()
            .map(|h| (h.session_id.as_str(), h.turn_index))
            .collect();
        assert_eq!(
            positions,
            [("second", 1), ("second", 0), ("first", 1), ("first", 0)]
        );
    }

    #[test]
    fn legacy_search_leaves_running_status_for_owner() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions").join("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let mut history = History::default();
        history.turns.push(Turn {
            prompt: "running message".into(),
            context: String::new(),
            model: "m".into(),
            attachments: vec![],
            entries: vec![],
            status: Status::Running,
        });
        std::fs::write(
            dir.join("conversation.json"),
            serde_json::to_vec(&history).unwrap(),
        )
        .unwrap();
        assert_eq!(
            search(root.path(), &["legacy".into()], &query("running"))
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(
            crate::read_history(&dir).unwrap().turns[0].status,
            Status::Running
        );
    }
}
