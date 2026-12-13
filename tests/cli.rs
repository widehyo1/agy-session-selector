use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicUsize, Ordering},
};

use rusqlite::{Connection, params};

static TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

const MAIN_FIXTURE: &str = include_str!("fixtures/main-session.jsonl");
const SUB_FIXTURE: &str = include_str!("fixtures/subagent-session.jsonl");

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_select-agy-session")
}

fn setup_agy_root(root: &Path) {
    let main_logs = root
        .join("brain")
        .join("conv-main")
        .join(".system_generated")
        .join("logs");
    let sub_logs = root
        .join("brain")
        .join("conv-sub")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&main_logs).unwrap();
    fs::create_dir_all(&sub_logs).unwrap();
    fs::write(main_logs.join("transcript_full.jsonl"), MAIN_FIXTURE).unwrap();
    fs::write(sub_logs.join("transcript_full.jsonl"), SUB_FIXTURE).unwrap();

    let conn = Connection::open(root.join("conversation_summaries.db")).unwrap();
    conn.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            workspace_uris TEXT NOT NULL DEFAULT '[]',
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0,
            agent_name TEXT NOT NULL DEFAULT '',
            raw_summary BLOB
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries(
             conversation_id, title, workspace_uris, parent_conversation_id,
             nesting_depth, agent_name
         ) VALUES (?1, ?2, ?3, '', 0, '')",
        params!["conv-main", "Main Title", r#"["file:///work/main"]"#],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO conversation_summaries(
             conversation_id, title, workspace_uris, parent_conversation_id,
             nesting_depth, agent_name
         ) VALUES (?1, ?2, ?3, ?4, 1, 'research')",
        params![
            "conv-sub",
            "Sub Title",
            r#"["file:///work/main"]"#,
            "conv-main"
        ],
    )
    .unwrap();
}

#[test]
fn version_and_help_succeed() {
    let version = Command::new(bin()).arg("--version").output().unwrap();
    assert!(version.status.success());
    let stdout = String::from_utf8_lossy(&version.stdout);
    assert!(stdout.starts_with("select-agy-session "));

    for args in [&["--help"][..], &["index", "--help"], &["replay", "--help"]] {
        let out = Command::new(bin()).args(args).output().unwrap();
        assert!(out.status.success(), "args={args:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("select-agy-session"));
    }
}

#[test]
fn index_subcommand_builds_and_incrementally_refreshes_database() {
    let dir = TempDir::new("agy-cli-index");
    let agy_root = dir.path().join("agy");
    setup_agy_root(&agy_root);
    let db = dir.path().join("index.sqlite3");

    let first = Command::new(bin())
        .args([
            "index",
            "--sessions-root",
            agy_root.to_str().unwrap(),
            "--output",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_out = String::from_utf8_lossy(&first.stdout);
    assert!(first_out.contains("rebuilt canonical index"));
    assert!(first_out.contains("stored 2 sessions"));
    assert!(first_out.contains("3 exec events"));

    let second = Command::new(bin())
        .args([
            "index",
            "--sessions-root",
            agy_root.to_str().unwrap(),
            "--output",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(second.status.success());
    let second_out = String::from_utf8_lossy(&second.stdout);
    assert!(second_out.contains("updated canonical index"));
    assert!(second_out.contains("kept 2 unchanged"));

    let conn = Connection::open(&db).unwrap();
    let (title, cwd, is_sub): (Option<String>, Option<String>, i64) = conn
        .query_row(
            "SELECT title, cwd, is_subsession FROM sessions WHERE id = 'conv-main'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(title.as_deref(), Some("Main Title"));
    assert_eq!(cwd.as_deref(), Some("/work/main"));
    assert_eq!(is_sub, 0);

    let (parent, agent): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT parent_session_id, agent_type FROM sessions WHERE id = 'conv-sub'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(parent.as_deref(), Some("conv-main"));
    assert_eq!(agent.as_deref(), Some("research"));
}

#[test]
fn replay_rejects_missing_file() {
    let out = Command::new(bin())
        .args(["replay", "/nonexistent/agy/transcript_full.jsonl"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("failed to read"));
}
