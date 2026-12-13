use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader},
    path::Path,
    time::Duration,
};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ConversationSummaryMeta {
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub repository_url: Option<String>,
    pub is_subsession: bool,
    pub parent_session_id: Option<String>,
    pub agent_type: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspaceMeta {
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub repository_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SummaryCatalog {
    by_id: HashMap<String, ConversationSummaryMeta>,
}

impl SummaryCatalog {
    /// Loads read-only metadata from `<sessions_root>/conversation_summaries.db`,
    /// `<sessions_root>/annotations/*.pbtxt`, and `<sessions_root>/history.jsonl`.
    /// Missing files are normal; unreadable files warn on stderr and degrade gracefully.
    pub(crate) fn load(sessions_root: &Path) -> Self {
        let mut catalog = Self::default();
        catalog.load_summaries_db(&sessions_root.join("conversation_summaries.db"));
        catalog.load_annotations(&sessions_root.join("annotations"));
        catalog.load_history_workspaces(&sessions_root.join("history.jsonl"));
        catalog
    }

    pub(crate) fn get(&self, conversation_id: &str) -> Option<&ConversationSummaryMeta> {
        self.by_id.get(conversation_id)
    }

    fn load_summaries_db(&mut self, db_path: &Path) {
        if !db_path.is_file() {
            return;
        }
        let conn = match Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => conn,
            Err(err) => {
                eprintln!("warning: {}: {err}", db_path.display());
                return;
            }
        };
        let _ = conn.busy_timeout(Duration::from_secs(5));

        if let Err(err) = self.read_summaries_table(&conn) {
            eprintln!("warning: {}: {err}", db_path.display());
        }
        if let Err(err) = self.read_parents_table(&conn) {
            eprintln!("warning: {}: {err}", db_path.display());
        }
    }

    fn read_summaries_table(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        let has_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'conversation_summaries')",
            [],
            |row| row.get(0),
        )?;
        if !has_table {
            return Ok(());
        }
        let mut stmt = conn.prepare(
            "SELECT conversation_id, title, workspace_uris, parent_conversation_id,
                    nesting_depth, agent_name, raw_summary
             FROM conversation_summaries",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<Vec<u8>>>(6)?,
            ))
        })?;

        for row in rows {
            let (
                conversation_id,
                title,
                workspace_uris,
                parent_conversation_id,
                nesting_depth,
                agent_name,
                raw_summary,
            ) = row?;
            let id = conversation_id.trim();
            if id.is_empty() {
                continue;
            }
            let ws = raw_summary
                .as_deref()
                .map(parse_raw_summary_workspace)
                .unwrap_or_default();
            let cwd = ws.cwd.or_else(|| {
                workspace_uris
                    .as_deref()
                    .and_then(first_workspace_uri_to_path)
            });
            let parent_session_id = nonblank(parent_conversation_id);
            let is_subsession = parent_session_id.is_some() || nesting_depth > 0;
            let agent_type = if is_subsession {
                nonblank(agent_name)
            } else {
                None
            };
            self.by_id.insert(
                id.to_owned(),
                ConversationSummaryMeta {
                    title: nonblank(title),
                    cwd,
                    branch: ws.branch,
                    repository_url: ws.repository_url,
                    is_subsession,
                    parent_session_id,
                    agent_type,
                },
            );
        }
        Ok(())
    }

    fn read_parents_table(&mut self, conn: &Connection) -> rusqlite::Result<()> {
        let has_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'conversation_parents')",
            [],
            |row| row.get(0),
        )?;
        if !has_table {
            return Ok(());
        }
        let mut stmt =
            conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (child_id, parent_id) = row?;
            let child_id = child_id.trim();
            let parent_id = parent_id.trim();
            if child_id.is_empty() || parent_id.is_empty() {
                continue;
            }
            let entry = self.by_id.entry(child_id.to_owned()).or_default();
            entry.is_subsession = true;
            if entry.parent_session_id.is_none() {
                entry.parent_session_id = Some(parent_id.to_owned());
            }
        }
        Ok(())
    }

    fn load_annotations(&mut self, annotations_dir: &Path) {
        let Ok(entries) = fs::read_dir(annotations_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("pbtxt") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Ok(contents) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(title) = parse_annotation_title(&contents) {
                let entry = self.by_id.entry(id.to_owned()).or_default();
                if entry.title.is_none() {
                    entry.title = Some(title);
                }
            }
        }
    }

    fn load_history_workspaces(&mut self, history_path: &Path) {
        let Ok(file) = fs::File::open(history_path) else {
            return;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(id) = value
                .get("conversationId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let Some(workspace) = value
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|ws| !ws.is_empty())
            else {
                continue;
            };
            let entry = self.by_id.entry(id.to_owned()).or_default();
            if entry.cwd.is_none() {
                entry.cwd = Some(workspace.to_owned());
            }
        }
    }
}

fn nonblank(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn first_workspace_uri_to_path(raw_json: &str) -> Option<String> {
    let uris: Vec<String> = serde_json::from_str(raw_json).ok()?;
    uris.into_iter().find_map(|uri| file_uri_to_path(&uri))
}

/// Converts `file:///path/with%20space` into `/path/with space`.
/// Plain absolute paths are returned as-is when non-blank.
pub(crate) fn file_uri_to_path(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_path = if let Some(rest) = trimmed.strip_prefix("file://localhost") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("file://") {
        rest
    } else if trimmed.starts_with('/') {
        trimmed
    } else {
        return None;
    };
    let decoded = percent_decode(raw_path);
    (!decoded.trim().is_empty()).then_some(decoded)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Normalizes git origin URLs into Claude-style `host/owner/repo` refs when possible:
/// - `https://github.com/owner/repo.git` -> `github.com/owner/repo`
/// - `ssh://git@github.com/owner/repo.git` -> `github.com/owner/repo`
/// - `git@github.com:owner/repo.git` -> `github.com/owner/repo`
///
/// Falls back to the raw origin URL, then `computed_name`.
pub(crate) fn normalize_repository_ref(
    origin_url: Option<&str>,
    computed_name: Option<&str>,
) -> Option<String> {
    if let Some(origin) = origin_url.map(str::trim).filter(|s| !s.is_empty()) {
        let stripped = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .or_else(|| origin.strip_prefix("ssh://"))
            .or_else(|| origin.strip_prefix("git://"));
        let normalized = if let Some(rest) = stripped {
            let without_user = match rest.split_once('@') {
                Some((_, after)) if !rest[..rest.find('@').unwrap_or(0)].contains('/') => after,
                _ => rest,
            };
            strip_git_suffix(without_user)
        } else if let Some((left, right)) = origin.split_once(':')
            && !left.contains('/')
            && !right.is_empty()
        {
            let host = left.rsplit_once('@').map_or(left, |(_, host)| host);
            let path = right.trim_start_matches('/');
            strip_git_suffix(&format!("{host}/{path}"))
        } else {
            strip_git_suffix(origin)
        };
        if !normalized.is_empty() {
            return Some(normalized);
        }
    }
    computed_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn strip_git_suffix(value: &str) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_owned()
}

/// Parses `title:"..."` from `annotations/<conversation-id>.pbtxt`.
pub(crate) fn parse_annotation_title(pbtxt: &str) -> Option<String> {
    for line in pbtxt.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("title:") else {
            continue;
        };
        let rest = rest.trim();
        if let Some(inner) = rest.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            let unescaped = unescape_pbtxt_string(inner);
            if !unescaped.trim().is_empty() {
                return Some(unescaped);
            }
        }
    }
    None
}

fn unescape_pbtxt_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Decodes workspace metadata from `conversation_summaries.raw_summary` protobuf wire bytes.
/// Field layout (verified from local `agy` SQLite rows):
/// - `raw_summary.9` (repeated Workspace) and fallback `raw_summary.17.1` (Metadata.workspace)
///   - `1`: workspace_folder_absolute_uri (string)
///   - `3`: repository (message) { `1`: computed_name, `2`: git_origin_url }
///   - `4`: branch_name (string)
pub(crate) fn parse_raw_summary_workspace(blob: &[u8]) -> WorkspaceMeta {
    let mut primary = WorkspaceMeta::default();
    let mut fallback = WorkspaceMeta::default();
    for field in ProtoFields::new(blob) {
        if let ProtoValue::Bytes(bytes) = field.value {
            match field.number {
                9 => merge_workspace(&mut primary, parse_workspace_msg(bytes)),
                17 => {
                    for sub in ProtoFields::new(bytes) {
                        if sub.number == 1
                            && let ProtoValue::Bytes(ws_bytes) = sub.value
                        {
                            merge_workspace(&mut fallback, parse_workspace_msg(ws_bytes));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    merge_workspace(&mut primary, fallback);
    primary
}

fn merge_workspace(target: &mut WorkspaceMeta, next: WorkspaceMeta) {
    if target.cwd.is_none() {
        target.cwd = next.cwd;
    }
    if target.branch.is_none() {
        target.branch = next.branch;
    }
    if target.repository_url.is_none() {
        target.repository_url = next.repository_url;
    }
}

fn parse_workspace_msg(bytes: &[u8]) -> WorkspaceMeta {
    let mut cwd = None;
    let mut branch = None;
    let mut computed_name = None;
    let mut origin_url = None;

    for field in ProtoFields::new(bytes) {
        if let ProtoValue::Bytes(chunk) = field.value {
            match field.number {
                1 if cwd.is_none() => {
                    if let Ok(uri) = std::str::from_utf8(chunk) {
                        cwd = file_uri_to_path(uri);
                    }
                }
                3 => {
                    for repo_field in ProtoFields::new(chunk) {
                        if let ProtoValue::Bytes(val) = repo_field.value
                            && let Ok(text) = std::str::from_utf8(val)
                        {
                            match repo_field.number {
                                1 if computed_name.is_none() => {
                                    computed_name = nonblank(Some(text.to_owned()));
                                }
                                2 if origin_url.is_none() => {
                                    origin_url = nonblank(Some(text.to_owned()));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                4 if branch.is_none() => {
                    if let Ok(text) = std::str::from_utf8(chunk) {
                        branch = nonblank(Some(text.to_owned()));
                    }
                }
                _ => {}
            }
        }
    }

    WorkspaceMeta {
        cwd,
        branch,
        repository_url: normalize_repository_ref(origin_url.as_deref(), computed_name.as_deref()),
    }
}

struct ProtoField<'a> {
    number: u32,
    value: ProtoValue<'a>,
}

enum ProtoValue<'a> {
    Bytes(&'a [u8]),
    Skipped,
}

struct ProtoFields<'a> {
    data: &'a [u8],
    offset: usize,
}

impl<'a> ProtoFields<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, offset: 0 }
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut value = 0_u64;
        let mut shift = 0_u32;
        while self.offset < self.data.len() && shift < 64 {
            let byte = self.data[self.offset];
            self.offset += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
        }
        None
    }
}

impl<'a> Iterator for ProtoFields<'a> {
    type Item = ProtoField<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.data.len() {
            return None;
        }
        let key = self.read_varint()?;
        let number = u32::try_from(key >> 3).ok()?;
        let wire_type = key & 0x7;
        let value = match wire_type {
            0 => {
                self.read_varint()?;
                ProtoValue::Skipped
            }
            1 => {
                if self.offset + 8 > self.data.len() {
                    self.offset = self.data.len();
                    return None;
                }
                self.offset += 8;
                ProtoValue::Skipped
            }
            2 => {
                let len = usize::try_from(self.read_varint()?).ok()?;
                let end = self.offset.checked_add(len)?;
                if end > self.data.len() {
                    self.offset = self.data.len();
                    return None;
                }
                let slice = &self.data[self.offset..end];
                self.offset = end;
                ProtoValue::Bytes(slice)
            }
            5 => {
                if self.offset + 4 > self.data.len() {
                    self.offset = self.data.len();
                    return None;
                }
                self.offset += 4;
                ProtoValue::Skipped
            }
            _ => {
                self.offset = self.data.len();
                return None;
            }
        };
        Some(ProtoField { number, value })
    }
}

/// Encodes a protobuf wire-format `raw_summary` blob for tests.
#[cfg(test)]
pub(crate) fn encode_test_raw_summary(
    workspace_uri: Option<&str>,
    computed_name: Option<&str>,
    origin_url: Option<&str>,
    branch: Option<&str>,
) -> Vec<u8> {
    fn write_varint(buf: &mut Vec<u8>, mut value: u64) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            buf.push(byte);
            if value == 0 {
                break;
            }
        }
    }
    fn write_bytes(buf: &mut Vec<u8>, field_number: u32, payload: &[u8]) {
        write_varint(buf, (u64::from(field_number) << 3) | 2);
        write_varint(buf, payload.len() as u64);
        buf.extend_from_slice(payload);
    }

    let mut repo = Vec::new();
    if let Some(name) = computed_name {
        write_bytes(&mut repo, 1, name.as_bytes());
    }
    if let Some(url) = origin_url {
        write_bytes(&mut repo, 2, url.as_bytes());
    }

    let mut ws = Vec::new();
    if let Some(uri) = workspace_uri {
        write_bytes(&mut ws, 1, uri.as_bytes());
    }
    if !repo.is_empty() {
        write_bytes(&mut ws, 3, &repo);
    }
    if let Some(branch) = branch {
        write_bytes(&mut ws, 4, branch.as_bytes());
    }

    let mut root = Vec::new();
    if !ws.is_empty() {
        write_bytes(&mut root, 9, &ws);
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_raw_summary_workspace_with_git_metadata() {
        let blob = encode_test_raw_summary(
            Some("file:///home/me/my%20repo"),
            Some("me/my-repo"),
            Some("https://github.com/me/my-repo.git"),
            Some("main"),
        );
        assert_eq!(
            parse_raw_summary_workspace(&blob),
            WorkspaceMeta {
                cwd: Some("/home/me/my repo".to_owned()),
                branch: Some("main".to_owned()),
                repository_url: Some("github.com/me/my-repo".to_owned()),
            }
        );
    }

    #[test]
    fn decodes_raw_summary_without_git_and_ignores_truncated_bytes() {
        let blob = encode_test_raw_summary(Some("file:///home/me/plain"), None, None, None);
        assert_eq!(
            parse_raw_summary_workspace(&blob),
            WorkspaceMeta {
                cwd: Some("/home/me/plain".to_owned()),
                branch: None,
                repository_url: None,
            }
        );
        assert_eq!(
            parse_raw_summary_workspace(&[0x4a, 0x7f, 0x01]),
            WorkspaceMeta::default()
        );
    }

    #[test]
    fn normalizes_https_ssh_scp_and_fallback_repositories() {
        assert_eq!(
            normalize_repository_ref(Some("https://github.com/owner/repo.git"), None).as_deref(),
            Some("github.com/owner/repo")
        );
        assert_eq!(
            normalize_repository_ref(Some("ssh://git@git.example.com/team/repo.git/"), None)
                .as_deref(),
            Some("git.example.com/team/repo")
        );
        assert_eq!(
            normalize_repository_ref(Some("git@github.com:owner/repo.git"), None).as_deref(),
            Some("github.com/owner/repo")
        );
        assert_eq!(
            normalize_repository_ref(None, Some("owner/repo")).as_deref(),
            Some("owner/repo")
        );
        assert_eq!(normalize_repository_ref(Some("   "), Some("")), None);
    }

    #[test]
    fn parses_annotation_pbtxt_titles() {
        assert_eq!(
            parse_annotation_title("title:\"Applying UX to AGY\"\n").as_deref(),
            Some("Applying UX to AGY")
        );
        assert_eq!(
            parse_annotation_title("title:\"앱 \\\"기능\\\" 수정\"\n").as_deref(),
            Some("앱 \"기능\" 수정")
        );
        assert_eq!(parse_annotation_title("title:\"   \""), None);
    }

    #[test]
    fn file_uri_handles_percent_encoding_and_localhost() {
        assert_eq!(
            file_uri_to_path("file:///home/me/a%20b").as_deref(),
            Some("/home/me/a b")
        );
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/work").as_deref(),
            Some("/tmp/work")
        );
        assert_eq!(file_uri_to_path("https://example.com"), None);
    }
}
