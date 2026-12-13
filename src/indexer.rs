use std::{
    collections::BTreeMap,
    env,
    path::{Component, Path, PathBuf},
};

use anyhow::{Result, bail};

use crate::{agy_meta::SummaryCatalog, cli::IndexOptions};

pub(crate) mod fts;
pub(crate) mod scan;
pub(crate) mod schema;
pub(crate) mod search;
pub(crate) mod store;

use scan::{ScanPlan, StoredSource, scan_sources};
use schema::{SchemaState, detect_schema};

pub(crate) type SessionKey = i64;
pub(crate) type ExecKey = i64;
pub(crate) type MessageKey = i64;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct IndexDelta {
    pub inserted_session_keys: Vec<SessionKey>,
    pub updated_session_keys: Vec<SessionKey>,
    pub deleted_session_keys: Vec<SessionKey>,
    pub inserted_exec_keys: Vec<ExecKey>,
    pub updated_exec_keys: Vec<ExecKey>,
    pub deleted_exec_keys: Vec<ExecKey>,
    pub inserted_message_keys: Vec<MessageKey>,
    pub updated_message_keys: Vec<MessageKey>,
    pub deleted_message_keys: Vec<MessageKey>,
    pub touched_session_keys: Vec<SessionKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexMode {
    Incremental,
    Rebuild,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexSummary {
    pub mode: IndexMode,
    pub scanned_files: usize,
    pub parsed_files: usize,
    pub new_files: usize,
    pub changed_files: usize,
    pub unchanged_files: usize,
    pub deleted_files: usize,
    pub unstable_files: usize,
    pub skipped_files: usize,
    pub session_rows: usize,
    pub exec_rows: usize,
    pub message_rows: usize,
    pub output: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexOutcome {
    pub summary: IndexSummary,
    pub delta: IndexDelta,
}

pub(crate) fn build_index(options: &IndexOptions) -> Result<IndexOutcome> {
    let root = absolute_lexical_path(&options.sessions_root)?;
    let mut conn = store::open_configured_connection(&options.output)?;
    fts::verify_runtime(&conn)?;
    let state = detect_schema(&conn)?;
    let mode = choose_mode(&state, &root, options.rebuild)?;
    let stored = match mode {
        IndexMode::Incremental => store::load_fingerprints(&conn)?,
        IndexMode::Rebuild => BTreeMap::<PathBuf, StoredSource>::new(),
    };
    let catalog = SummaryCatalog::load(&root);
    let plan = scan_sources(&root, &stored, &catalog, mode == IndexMode::Rebuild)?;

    let tx = store::begin_immediate(&mut conn)?;
    let fts_mode = match mode {
        IndexMode::Incremental => fts::preflight(&tx)?,
        IndexMode::Rebuild => fts::FtsSyncMode::Populate,
    };
    let mut delta = match mode {
        IndexMode::Incremental => store::apply_incremental(&tx, &root, &plan, &catalog)?,
        IndexMode::Rebuild => store::apply_rebuild(&tx, &root, &plan)?,
    };
    match fts_mode {
        fts::FtsSyncMode::Delta => fts::apply_delta(&tx, &delta)?,
        fts::FtsSyncMode::Populate => fts::populate_all(&tx)?,
        fts::FtsSyncMode::Rebuild => fts::rebuild(&tx)?,
    }
    fts::verify_invariants(&tx, fts_mode != fts::FtsSyncMode::Delta)?;
    fts::mark_clean(&tx)?;
    let quick_check = options.quick_check
        || mode == IndexMode::Rebuild
        || fts_mode != fts::FtsSyncMode::Delta
        || !plan.new_sources.is_empty()
        || !plan.changed_sources.is_empty()
        || !plan.deleted_paths.is_empty()
        || !delta.touched_session_keys.is_empty();
    store::verify_invariants(&tx, quick_check)?;
    store::set_schema_version(&tx)?;
    let counts = store::query_counts(&tx)?;
    tx.commit()?;
    store::normalize_delta(&mut delta);

    Ok(IndexOutcome {
        summary: summary_from(mode, &plan, counts, options.output.clone()),
        delta,
    })
}

fn choose_mode(state: &SchemaState, root: &Path, rebuild: bool) -> Result<IndexMode> {
    match state {
        SchemaState::Empty => Ok(IndexMode::Rebuild),
        SchemaState::Current { sessions_root }
            if rebuild || sessions_root.to_string_lossy() != root.to_string_lossy() =>
        {
            Ok(IndexMode::Rebuild)
        }
        SchemaState::Current { .. } => Ok(IndexMode::Incremental),
        SchemaState::Future { version } => bail!(
            "index schema version {version} is newer than supported version {}; refusing to overwrite it",
            schema::SCHEMA_VERSION
        ),
        SchemaState::Unknown { version, reason } if !rebuild => bail!(
            "unrecognized index schema version {version}: {reason}; run index --rebuild to replace it"
        ),
        SchemaState::Unknown { .. } => Ok(IndexMode::Rebuild),
    }
}

fn summary_from(
    mode: IndexMode,
    plan: &ScanPlan,
    counts: store::StoredCounts,
    output: PathBuf,
) -> IndexSummary {
    IndexSummary {
        mode,
        scanned_files: plan.scanned_files,
        parsed_files: plan.new_sources.len() + plan.changed_sources.len(),
        new_files: plan.new_sources.len(),
        changed_files: plan.changed_sources.len(),
        unchanged_files: plan.unchanged_paths.len(),
        deleted_files: plan.deleted_paths.len(),
        unstable_files: plan.unstable_paths.len(),
        skipped_files: counts.skipped_files,
        session_rows: counts.session_rows,
        exec_rows: counts.exec_rows,
        message_rows: counts.message_rows,
        output,
    }
}

pub(crate) fn format_summary(summary: &IndexSummary) -> String {
    let action = match summary.mode {
        IndexMode::Incremental => "updated",
        IndexMode::Rebuild => "rebuilt",
    };
    format!(
        "{action} canonical index at {}: scanned {} jsonl files; parsed {} ({} new, {} changed), kept {} unchanged, removed {} deleted, deferred {} unstable, skipped {}; stored {} sessions, {} messages and {} exec events",
        summary.output.display(),
        summary.scanned_files,
        summary.parsed_files,
        summary.new_files,
        summary.changed_files,
        summary.unchanged_files,
        summary.deleted_files,
        summary.unstable_files,
        summary.skipped_files,
        summary.session_rows,
        summary.message_rows,
        summary.exec_rows,
    )
}

pub(crate) fn absolute_lexical_path(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Path::new("/")),
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.parent().is_some() {
                    normalized.pop();
                }
            }
            Component::Normal(value) => normalized.push(value),
        }
    }
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs};

    use rusqlite::Connection;

    use super::*;
    use crate::test_support::{SessionFixture, table_count, table_exists};

    fn options(fixture: &SessionFixture, db: PathBuf) -> IndexOptions {
        IndexOptions {
            output: db,
            sessions_root: fixture.sessions_root(),
            rebuild: false,
            quick_check: false,
            include_subsessions: false,
            include_empty_messages: false,
            include_exec: false,
        }
    }

    #[test]
    fn canonical_rebuild_stores_exec_and_preserves_keys_on_unchanged_refresh() {
        let fixture = SessionFixture::new();
        fixture.write_session_with_exec();
        let db = fixture.path("index.sqlite3");
        let opts = options(&fixture, db.clone());

        let outcome = build_index(&opts).unwrap();
        assert_eq!(outcome.summary.mode, IndexMode::Rebuild);
        assert_eq!(outcome.summary.session_rows, 1);
        assert_eq!(outcome.summary.exec_rows, 3);

        let conn = Connection::open(&db).unwrap();
        assert_eq!(table_count(&conn, "sessions"), 1);
        assert_eq!(table_count(&conn, "exec_events"), 3);
        assert!(table_exists(&conn, "source_files"));
        assert!(table_exists(&conn, "sessions_fts"));
        let session_key: i64 = conn
            .query_row("SELECT session_key FROM sessions", [], |r| r.get(0))
            .unwrap();
        drop(conn);

        let second = build_index(&opts).unwrap();
        assert_eq!(second.summary.mode, IndexMode::Incremental);
        assert_eq!(second.summary.parsed_files, 0);
        assert_eq!(second.summary.unchanged_files, 1);
        assert_eq!(second.delta, IndexDelta::default());

        let conn = Connection::open(&db).unwrap();
        let after_key: i64 = conn
            .query_row("SELECT session_key FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after_key, session_key);
    }

    #[test]
    fn summary_metadata_rename_syncs_without_reparsing_transcript() {
        let fixture = SessionFixture::new();
        fixture.write_session_with_exec();
        let db = fixture.path("index.sqlite3");
        let opts = options(&fixture, db.clone());
        build_index(&opts).unwrap();

        let conn = Connection::open(&db).unwrap();
        let before_key: i64 = conn
            .query_row("SELECT session_key FROM sessions", [], |r| r.get(0))
            .unwrap();
        drop(conn);

        // Update title only in conversation_summaries.db without touching transcript_full.jsonl.
        fixture.update_summary_title("main-session", "Renamed Title");
        let outcome = build_index(&opts).unwrap();
        assert_eq!(outcome.summary.mode, IndexMode::Incremental);
        assert_eq!(outcome.summary.parsed_files, 0);
        assert_eq!(outcome.summary.unchanged_files, 1);
        assert_eq!(outcome.delta.updated_session_keys, vec![before_key]);

        let conn = Connection::open(&db).unwrap();
        let (after_key, title): (i64, Option<String>) = conn
            .query_row("SELECT session_key, title FROM sessions", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(after_key, before_key);
        assert_eq!(title.as_deref(), Some("Renamed Title"));
    }

    #[test]
    fn canonical_rebuild_stores_all_classes_and_view_filters_at_read_time() {
        let fixture = SessionFixture::new();
        let normal = fixture.write_session_with_exec();
        let subsession = fixture.write_named_session("sub-session", "worker task", true);
        let empty = fixture.write_named_session("empty-session", "   ", false);
        fixture.write_no_meta("no-meta");
        let db = fixture.path("index.sqlite3");

        let outcome = build_index(&options(&fixture, db.clone())).unwrap();
        assert_eq!(outcome.summary.scanned_files, 4);
        assert_eq!(outcome.summary.parsed_files, 4);
        assert_eq!(outcome.summary.skipped_files, 1);
        assert_eq!(outcome.summary.session_rows, 3);
        assert_eq!(outcome.summary.exec_rows, 3);

        let paths = |view| {
            store::load_sessions_with_view(&db, view)
                .unwrap()
                .into_iter()
                .map(|row| row.path)
                .collect::<BTreeSet<_>>()
        };
        assert_eq!(
            paths(store::SessionView::default()),
            BTreeSet::from([normal.clone()])
        );
        assert_eq!(
            paths(store::SessionView {
                include_subsessions: true,
                include_empty_messages: false,
            }),
            BTreeSet::from([normal.clone(), subsession])
        );
        assert_eq!(
            paths(store::SessionView {
                include_subsessions: false,
                include_empty_messages: true,
            }),
            BTreeSet::from([empty, normal])
        );
    }

    #[test]
    fn deleted_source_cascades_and_reports_deleted_keys() {
        let fixture = SessionFixture::new();
        let source = fixture.write_session_with_exec();
        let db = fixture.path("index.sqlite3");
        let opts = options(&fixture, db.clone());
        build_index(&opts).unwrap();
        fs::remove_file(source).unwrap();

        let outcome = build_index(&opts).unwrap();
        assert_eq!(outcome.summary.deleted_files, 1);
        assert_eq!(outcome.summary.session_rows, 0);
        assert_eq!(outcome.summary.exec_rows, 0);
        let conn = Connection::open(db).unwrap();
        assert_eq!(table_count(&conn, "sessions"), 0);
        assert_eq!(table_count(&conn, "exec_events"), 0);
    }
}
