use std::{
    env, fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use rusqlite::{Connection, params};
use serde_json::json;

use crate::agy_meta::encode_test_raw_summary;

static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

const MAIN_FIXTURE: &str = include_str!("../tests/fixtures/main-session.jsonl");

pub(crate) struct SessionFixture {
    root: PathBuf,
}

impl SessionFixture {
    pub(crate) fn new() -> Self {
        let id = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!(
            "agy-session-selector-test-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("agy-root").join("brain")).unwrap();
        let fixture = Self { root };
        fixture.init_summaries_db();
        fixture
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    pub(crate) fn sessions_root(&self) -> PathBuf {
        self.root.join("agy-root")
    }

    fn summaries_db_path(&self) -> PathBuf {
        self.sessions_root().join("conversation_summaries.db")
    }

    fn init_summaries_db(&self) {
        let conn = Connection::open(self.summaries_db_path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time DATETIME NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL DEFAULT '[]',
                status TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                raw_summary BLOB
             );
             CREATE TABLE IF NOT EXISTS conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL
             ) WITHOUT ROWID;",
        )
        .unwrap();
    }

    pub(crate) fn transcript_path(&self, conv_id: &str) -> PathBuf {
        let dir = self
            .sessions_root()
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&dir).unwrap();
        dir.join("transcript_full.jsonl")
    }
}

pub(crate) struct SummarySeed<'a> {
    pub conv_id: &'a str,
    pub title: &'a str,
    pub cwd: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub origin_url: Option<&'a str>,
    pub parent_id: Option<&'a str>,
    pub agent_name: Option<&'a str>,
}

impl SessionFixture {
    pub(crate) fn upsert_summary(&self, seed: SummarySeed<'_>) {
        let conn = Connection::open(self.summaries_db_path()).unwrap();
        let uri = seed.cwd.map(|c| format!("file://{c}"));
        let workspace_uris = match &uri {
            Some(u) => serde_json::to_string(&vec![u]).unwrap(),
            None => "[]".to_owned(),
        };
        let raw = encode_test_raw_summary(uri.as_deref(), None, seed.origin_url, seed.branch);
        let nesting_depth = if seed.parent_id.is_some() {
            1_i64
        } else {
            0_i64
        };
        conn.execute(
            "INSERT OR REPLACE INTO conversation_summaries(
                 conversation_id, title, workspace_uris, parent_conversation_id,
                 nesting_depth, agent_name, raw_summary
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                seed.conv_id,
                seed.title,
                workspace_uris,
                seed.parent_id.unwrap_or(""),
                nesting_depth,
                seed.agent_name.unwrap_or(""),
                raw,
            ],
        )
        .unwrap();
        if let Some(parent) = seed.parent_id {
            conn.execute(
                "INSERT OR REPLACE INTO conversation_parents(conversation_id, parent_id)
                 VALUES (?1, ?2)",
                params![seed.conv_id, parent],
            )
            .unwrap();
        }
    }

    pub(crate) fn update_summary_title(&self, conv_id: &str, title: &str) {
        let conn = Connection::open(self.summaries_db_path()).unwrap();
        conn.execute(
            "UPDATE conversation_summaries SET title = ?1 WHERE conversation_id = ?2",
            params![title, conv_id],
        )
        .unwrap();
    }

    pub(crate) fn write_session_with_exec(&self) -> PathBuf {
        let path = self.transcript_path("main-session");
        fs::write(&path, MAIN_FIXTURE).unwrap();
        self.upsert_summary(SummarySeed {
            conv_id: "main-session",
            title: "Main Session Title",
            cwd: Some("/repo/app"),
            branch: Some("main"),
            origin_url: Some("https://github.com/owner/app.git"),
            parent_id: None,
            agent_name: None,
        });
        path
    }

    pub(crate) fn write_named_session(
        &self,
        conv_id: &str,
        first_message: &str,
        is_subsession: bool,
    ) -> PathBuf {
        let path = self.transcript_path(conv_id);
        let user_line = json!({
            "step_index": 0,
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "created_at": "2026-12-13T07:15:00Z",
            "content": format!("<USER_REQUEST>\n{first_message}\n</USER_REQUEST>")
        });
        let reply_line = json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-13T07:15:05Z",
            "content": "acknowledged"
        });
        fs::write(&path, format!("{user_line}\n{reply_line}\n")).unwrap();
        let title = format!("Title {conv_id}");
        self.upsert_summary(SummarySeed {
            conv_id,
            title: &title,
            cwd: Some("/repo/work"),
            branch: Some("main"),
            origin_url: Some("https://github.com/owner/work.git"),
            parent_id: is_subsession.then_some("main-session"),
            agent_name: is_subsession.then_some("research"),
        });
        path
    }

    pub(crate) fn write_no_meta(&self, conv_id: &str) -> PathBuf {
        let path = self.transcript_path(conv_id);
        fs::write(
            &path,
            "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"only system\"}\n",
        )
        .unwrap();
        path
    }
}

impl Drop for SessionFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn table_count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        params![name],
        |row| row.get(0),
    )
    .unwrap()
}
