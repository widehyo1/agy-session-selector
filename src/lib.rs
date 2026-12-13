use std::{
    collections::VecDeque,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde_json::Value;

use agy_meta::{ConversationSummaryMeta, SummaryCatalog};
use session_event::RecordKind;

mod agy_meta;
mod application;
mod cli;
mod indexer;
mod replay;
mod selector;
mod session_event;
mod terminal;
mod ui;
mod ui_state;

#[cfg(test)]
mod test_support;

const EXEC_CALL_STRIDE: usize = 1024;

pub fn run_from_args<I>(args: I) -> Result<()>
where
    I: IntoIterator<Item = String>,
{
    match cli::parse_args(args.into_iter())? {
        cli::CliAction::Run(command) => application::run(command),
        cli::CliAction::PrintHelp(topic) => {
            println!("{}", cli::help_text(topic));
            Ok(())
        }
        cli::CliAction::PrintVersion => {
            println!("select-agy-session {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRow {
    pub path: PathBuf,
    pub id: Option<String>,
    pub timestamp: Option<String>,
    pub cwd: Option<String>,
    pub repository_url: Option<String>,
    pub branch: Option<String>,
    pub first_message: String,
    pub is_subsession: bool,
    pub title: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_type: Option<String>,
    // When the transcript file was last written, ISO 8601 UTC to the minute.
    // Only the selector's index queries fill it; it approximates the last activity.
    pub file_modified_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecEvent {
    pub session_path: PathBuf,
    pub session_id: Option<String>,
    pub event_index: usize,
    pub call_id: Option<String>,
    pub kind: String,
    pub name: Option<String>,
    pub command: String,
    pub output: String,
    /// When the `run_command` execution started (UTC RFC 3339), falling back to
    /// the `PLANNER_RESPONSE` timestamp.
    pub called_at: Option<String>,
    /// When the `run_command` execution completed (UTC RFC 3339).
    pub result_at: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CollectOptions {
    pub include_subsessions: bool,
    pub include_empty_messages: bool,
    pub include_exec: bool,
}

#[derive(Debug, Clone)]
pub struct CollectedSessionData {
    pub rows: Vec<SessionRow>,
    pub exec_events: Vec<ExecEvent>,
    pub total_files: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedSessionFile {
    pub(crate) row: SessionRow,
    pub(crate) exec_events: Vec<ExecEvent>,
    pub(crate) message_events: Vec<MessageEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MessageEvent {
    pub event_index: usize,
    pub role: session_event::MessageRole,
    pub content: String,
}

/// Extracts `<conversation-id>` from
/// `.../<conversation-id>/.system_generated/logs/transcript_full.jsonl` (or `transcript.jsonl`).
pub fn extract_conversation_id(path: &Path) -> Option<String> {
    let file_name = path.file_name()?.to_str()?;
    if file_name != "transcript_full.jsonl" && file_name != "transcript.jsonl" {
        return None;
    }
    let logs_dir = path.parent()?;
    if logs_dir.file_name()?.to_str()? != "logs" {
        return None;
    }
    let sys_dir = logs_dir.parent()?;
    if sys_dir.file_name()?.to_str()? != ".system_generated" {
        return None;
    }
    let conv_id = sys_dir.parent()?.file_name()?.to_str()?.trim();
    (!conv_id.is_empty()).then(|| conv_id.to_owned())
}

fn fallback_session_id(path: &Path) -> String {
    extract_conversation_id(path).unwrap_or_else(|| {
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    })
}

pub fn parse_session_file(path: &Path) -> Result<Option<SessionRow>> {
    Ok(parse_session_file_data_with_meta(path, false, None)?.map(|data| data.row))
}

pub(crate) fn parse_session_file_data_with_meta(
    path: &Path,
    include_exec: bool,
    meta: Option<&ConversationSummaryMeta>,
) -> Result<Option<ParsedSessionFile>> {
    let file =
        fs::File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let reader = BufReader::new(file);
    let mut seen_conversation = false;
    let mut timestamp: Option<String> = None;
    let mut best_first_user_message = None;
    let mut exec_events: Vec<ExecEvent> = Vec::new();
    let mut message_events: Vec<MessageEvent> = Vec::new();
    // Positional queue pairing `PLANNER_RESPONSE.tool_calls[]` 1:1 with subsequent `GENERIC` steps.
    let mut pending_calls: VecDeque<Option<usize>> = VecDeque::new();
    let mut dropped_exec_calls = 0_usize;

    for (line_number, line) in reader.lines().enumerate() {
        let line =
            line.with_context(|| format!("failed to read {}:{}", path.display(), line_number + 1))?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let kind = match session_event::record_kind(line) {
            Ok(RecordKind::Other) => {
                pending_calls.clear();
                continue;
            }
            Ok(kind) => kind,
            Err(err) => {
                warn_invalid_json(path, line_number, &err);
                continue;
            }
        };
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                warn_invalid_json(path, line_number, &err);
                continue;
            }
        };

        if timestamp.is_none() {
            timestamp = record_timestamp_utc(&value);
        }

        match kind {
            RecordKind::UserInput => {
                seen_conversation = true;
                pending_calls.clear();
                if let Some(candidate) = session_event::first_user_message_candidate(&value)
                    && !candidate.content.trim().is_empty()
                {
                    best_first_user_message =
                        prefer_first_user_message(best_first_user_message, line_number, candidate);
                }
                if include_exec
                    && let Some(message) = session_event::normalize_message_record(&value)
                {
                    message_events.push(MessageEvent {
                        event_index: line_number,
                        role: message.role,
                        content: message.content,
                    });
                }
            }
            RecordKind::PlannerResponse => {
                seen_conversation = true;
                pending_calls.clear();
                if include_exec {
                    if let Some(message) = session_event::normalize_message_record(&value) {
                        message_events.push(MessageEvent {
                            event_index: line_number,
                            role: message.role,
                            content: message.content,
                        });
                    }
                    let called_at = record_timestamp_utc(&value);
                    for (call_idx, tool_call) in session_event::planner_tool_calls(&value)
                        .into_iter()
                        .enumerate()
                    {
                        if tool_call.name == "run_command"
                            && let Some(command) = tool_call.command_line
                        {
                            if call_idx >= EXEC_CALL_STRIDE {
                                dropped_exec_calls += 1;
                                pending_calls.push_back(None);
                                continue;
                            }
                            let exec_idx = exec_events.len();
                            exec_events.push(ExecEvent {
                                session_path: path.to_path_buf(),
                                session_id: None,
                                event_index: line_number * EXEC_CALL_STRIDE + call_idx,
                                call_id: Some(format!("line-{line_number}-{call_idx}")),
                                kind: "tool_call".to_owned(),
                                name: Some("run_command".to_owned()),
                                command,
                                output: String::new(),
                                called_at: called_at.clone(),
                                result_at: None,
                            });
                            pending_calls.push_back(Some(exec_idx));
                        } else {
                            pending_calls.push_back(None);
                        }
                    }
                }
            }
            RecordKind::Generic => {
                if include_exec
                    && let Some(slot) = pending_calls.pop_front()
                    && let Some(exec_idx) = slot
                    && let Some(result) = session_event::parse_generic_result(&value)
                {
                    let event = &mut exec_events[exec_idx];
                    event.output = result.output;
                    if let Some(step_idx) = result.step_index {
                        event.call_id = Some(format!("step-{step_idx}"));
                    }
                    if let Some(created) = result.created_at_utc {
                        event.called_at = Some(created);
                    }
                    event.result_at = result.completed_at_utc;
                }
            }
            RecordKind::SystemMessage | RecordKind::Other => {
                pending_calls.clear();
            }
        }
    }

    if dropped_exec_calls > 0 {
        eprintln!(
            "warning: {}: skipped {dropped_exec_calls} run_command calls exceeding {EXEC_CALL_STRIDE} per record",
            path.display()
        );
    }
    if !seen_conversation {
        return Ok(None);
    }

    let id = fallback_session_id(path);
    let summary = meta.cloned().unwrap_or_default();
    let row = SessionRow {
        path: path.to_path_buf(),
        id: Some(id),
        timestamp,
        cwd: summary.cwd,
        repository_url: summary.repository_url,
        branch: summary.branch,
        first_message: best_first_user_message
            .map(|(_, candidate)| candidate.content)
            .unwrap_or_default(),
        is_subsession: summary.is_subsession,
        title: summary.title,
        parent_session_id: summary.parent_session_id,
        agent_type: summary.agent_type,
        file_modified_at: None,
    };
    for event in &mut exec_events {
        event.session_id = row.id.clone();
    }
    Ok(Some(ParsedSessionFile {
        row,
        exec_events,
        message_events,
    }))
}

fn record_timestamp_utc(value: &Value) -> Option<String> {
    value
        .get("created_at")
        .and_then(Value::as_str)
        .and_then(session_event::rfc3339_to_utc)
}

fn warn_invalid_json(path: &Path, line_number: usize, err: &serde_json::Error) {
    eprintln!(
        "warning: {}:{}: invalid json: {err}",
        path.display(),
        line_number + 1
    );
}

fn prefer_first_user_message(
    current: Option<(usize, session_event::FirstUserMessageCandidate)>,
    line: usize,
    next: session_event::FirstUserMessageCandidate,
) -> Option<(usize, session_event::FirstUserMessageCandidate)> {
    match current {
        Some(current) if current.1.confidence >= next.confidence => Some(current),
        _ => Some((line, next)),
    }
}

pub fn should_include_row(row: &SessionRow, options: CollectOptions) -> bool {
    if !options.include_empty_messages && row.first_message.trim().is_empty() {
        return false;
    }
    if !options.include_subsessions && row.is_subsession {
        return false;
    }
    true
}

pub fn session_date(row: &SessionRow) -> String {
    row.timestamp
        .as_deref()
        .map(|timestamp| timestamp.chars().take(10).collect())
        .unwrap_or_default()
}

pub fn searchable_text(row: &SessionRow) -> String {
    [
        row.first_message.as_str(),
        row.title.as_deref().unwrap_or_default(),
        row.agent_type.as_deref().unwrap_or_default(),
        row.cwd.as_deref().unwrap_or_default(),
        row.repository_url.as_deref().unwrap_or_default(),
        row.branch.as_deref().unwrap_or_default(),
        row.timestamp.as_deref().unwrap_or_default(),
        &session_date(row),
    ]
    .join("\n")
    .to_lowercase()
}

pub fn filter_sessions(rows: &[SessionRow], query: &str) -> Vec<SessionRow> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();

    if terms.is_empty() {
        return rows.to_vec();
    }

    rows.iter()
        .filter(|row| {
            let haystack = searchable_text(row);
            terms.iter().all(|term| haystack.contains(term))
        })
        .cloned()
        .collect()
}

pub fn collect_rows(
    sessions_root: &Path,
    options: CollectOptions,
) -> Result<(Vec<SessionRow>, usize, usize)> {
    let data = collect_session_data(sessions_root, options)?;
    Ok((data.rows, data.total_files, data.skipped))
}

pub fn collect_session_data(
    sessions_root: &Path,
    options: CollectOptions,
) -> Result<CollectedSessionData> {
    let paths = session_jsonl_paths(sessions_root)?;
    let catalog = SummaryCatalog::load(sessions_root);

    let mut rows = Vec::new();
    let mut exec_events = Vec::new();
    let mut skipped = 0;
    let total = paths.len();

    for path in paths {
        let conv_id = extract_conversation_id(&path);
        let meta = conv_id.as_deref().and_then(|id| catalog.get(id));
        match parse_session_file_data_with_meta(&path, options.include_exec, meta)? {
            Some(data) if should_include_row(&data.row, options) => {
                rows.push(data.row);
                if options.include_exec {
                    exec_events.extend(data.exec_events);
                }
            }
            _ => skipped += 1,
        }
    }

    Ok(CollectedSessionData {
        rows,
        exec_events,
        total_files: total,
        skipped,
    })
}

/// Discovers AGY transcripts under `<root>/brain/<conversation-id>/.system_generated/logs/`.
/// Prefers `transcript_full.jsonl` and falls back to `transcript.jsonl` only when absent.
/// Ignores `chunks/`, `steps/`, and any other files.
pub fn session_jsonl_paths(sessions_root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let brain = sessions_root.join("brain");
    if !brain.exists() {
        return Ok(out);
    }

    for conv_dir in read_dirs(&brain)? {
        let logs = conv_dir.join(".system_generated").join("logs");
        if !logs.is_dir() {
            continue;
        }
        let full = logs.join("transcript_full.jsonl");
        let compact = logs.join("transcript.jsonl");
        // Check with symlink_metadata so broken symlinks surface as scan errors rather than vanishing.
        if fs::symlink_metadata(&full).is_ok() {
            out.push(full);
        } else if fs::symlink_metadata(&compact).is_ok() {
            out.push(compact);
        }
    }

    out.sort();
    Ok(out)
}

pub fn recreate_database(db_path: &Path, rows: &[SessionRow]) -> Result<()> {
    recreate_database_with_exec(db_path, rows, None)
}

pub fn recreate_database_with_exec(
    db_path: &Path,
    rows: &[SessionRow],
    exec_events: Option<&[ExecEvent]>,
) -> Result<()> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let mut conn = Connection::open(db_path)
        .with_context(|| format!("failed to open {}", db_path.display()))?;
    conn.execute("DROP TABLE IF EXISTS sessions", [])?;
    conn.execute(
        r#"
        CREATE TABLE sessions (
            path TEXT,
            id TEXT,
            timestamp TEXT,
            cwd TEXT,
            repository_url TEXT,
            branch TEXT,
            first_message TEXT
        )
        "#,
        [],
    )?;

    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            r#"
            INSERT INTO sessions (
                path, id, timestamp, cwd, repository_url, branch, first_message
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
        )?;

        for row in rows {
            stmt.execute(params![
                row.path.to_string_lossy().as_ref(),
                row.id.as_deref(),
                row.timestamp.as_deref(),
                row.cwd.as_deref(),
                row.repository_url.as_deref(),
                row.branch.as_deref(),
                row.first_message.as_str(),
            ])?;
        }
    }
    tx.commit()?;

    if let Some(exec_events) = exec_events {
        conn.execute("DROP TABLE IF EXISTS exec_events", [])?;
        conn.execute(
            r#"
            CREATE TABLE exec_events (
                session_path TEXT NOT NULL,
                session_id TEXT,
                event_index INTEGER NOT NULL,
                call_id TEXT,
                kind TEXT NOT NULL,
                name TEXT,
                command TEXT,
                output TEXT
            )
            "#,
            [],
        )?;

        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO exec_events (
                    session_path, session_id, event_index, call_id, kind, name, command, output
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                "#,
            )?;

            for event in exec_events {
                stmt.execute(params![
                    event.session_path.to_string_lossy().as_ref(),
                    event.session_id.as_deref(),
                    event.event_index as i64,
                    event.call_id.as_deref(),
                    event.kind.as_str(),
                    event.name.as_deref(),
                    event.command.as_str(),
                    event.output.as_str(),
                ])?;
            }
        }
        tx.commit()?;
    } else {
        conn.execute("DROP TABLE IF EXISTS exec_events", [])?;
    }
    Ok(())
}

pub fn load_sessions(db_path: &Path) -> Result<Vec<SessionRow>> {
    indexer::store::load_sessions_with_view(db_path, indexer::store::SessionView::default())
}

fn read_dirs(path: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(path).with_context(|| format!("failed to read {}", path.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::SessionFixture;

    #[test]
    fn extract_conversation_id_matches_brain_layout_only() {
        assert_eq!(
            extract_conversation_id(Path::new(
                "/home/me/.gemini/antigravity-cli/brain/conv-123/.system_generated/logs/transcript_full.jsonl"
            ))
            .as_deref(),
            Some("conv-123")
        );
        assert_eq!(
            extract_conversation_id(Path::new(
                "/home/me/.gemini/antigravity-cli/brain/conv-123/.system_generated/logs/transcript.jsonl"
            ))
            .as_deref(),
            Some("conv-123")
        );
        assert_eq!(
            extract_conversation_id(Path::new("/tmp/other/transcript_full.jsonl")),
            None
        );
    }

    #[test]
    fn session_jsonl_paths_prefers_full_and_falls_back_to_compact() {
        let fixture = SessionFixture::new();
        let full = fixture.write_named_session("conv-full", "hello", false);
        // Also add transcript.jsonl alongside transcript_full.jsonl: full must win.
        fs::write(full.with_file_name("transcript.jsonl"), "{}\n").unwrap();

        let compact_logs = fixture
            .sessions_root()
            .join("brain")
            .join("conv-compact")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&compact_logs).unwrap();
        let compact = compact_logs.join("transcript.jsonl");
        fs::write(&compact, "{}\n").unwrap();
        // Chunks dir must not be visited.
        let chunks = compact_logs.join("chunks");
        fs::create_dir_all(&chunks).unwrap();
        fs::write(chunks.join("transcript_full.jsonl"), "{}\n").unwrap();

        assert_eq!(
            session_jsonl_paths(&fixture.sessions_root()).unwrap(),
            vec![compact, full]
        );
    }

    #[test]
    fn parses_parallel_run_command_calls_with_timestamps_and_step_call_ids() {
        let fixture = SessionFixture::new();
        let path = fixture.write_session_with_exec();
        let catalog = SummaryCatalog::load(&fixture.sessions_root());
        let conv_id = extract_conversation_id(&path).unwrap();
        let parsed = parse_session_file_data_with_meta(&path, true, catalog.get(&conv_id))
            .unwrap()
            .unwrap();

        assert_eq!(parsed.row.id.as_deref(), Some("main-session"));
        assert_eq!(parsed.row.first_message, "real user request");
        assert_eq!(parsed.row.title.as_deref(), Some("Main Session Title"));
        assert_eq!(parsed.row.cwd.as_deref(), Some("/repo/app"));
        assert_eq!(parsed.row.branch.as_deref(), Some("main"));
        assert_eq!(
            parsed.row.repository_url.as_deref(),
            Some("github.com/owner/app")
        );

        assert_eq!(parsed.exec_events.len(), 3);
        assert_eq!(parsed.exec_events[0].command, "sed -n '1,10p' README.md");
        assert_eq!(parsed.exec_events[0].call_id.as_deref(), Some("step-3"));
        assert_eq!(
            parsed.exec_events[0].called_at.as_deref(),
            Some("2026-12-13T07:13:17Z")
        );
        assert_eq!(
            parsed.exec_events[0].result_at.as_deref(),
            Some("2026-12-13T07:13:18Z")
        );
        assert!(parsed.exec_events[0].output.contains("Script completed"));

        // Second parallel call in the same PLANNER_RESPONSE record is preserved!
        assert_eq!(parsed.exec_events[1].command, "git status");
        assert_eq!(parsed.exec_events[1].call_id.as_deref(), Some("step-4"));
        assert_ne!(
            parsed.exec_events[0].event_index,
            parsed.exec_events[1].event_index
        );

        assert_eq!(parsed.exec_events[2].command, "cargo test");
        assert_eq!(parsed.exec_events[2].call_id.as_deref(), Some("step-6"));
    }

    #[test]
    fn searchable_text_includes_title_and_agent_type() {
        let row = SessionRow {
            first_message: "fix bug".to_owned(),
            title: Some("Auth Refactor".to_owned()),
            agent_type: Some("research".to_owned()),
            cwd: Some("/work/app".to_owned()),
            ..SessionRow::default()
        };
        let hay = searchable_text(&row);
        assert!(hay.contains("auth refactor"));
        assert!(hay.contains("research"));
        assert!(hay.contains("fix bug"));
    }
}
