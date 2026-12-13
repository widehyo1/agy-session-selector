# Changelog

## 0.1.0

- Initial `select-agy-session` single-binary release porting the
  `claude-session-selector` 0.3.3 UX to local Google Antigravity CLI (`agy`)
  sessions (`~/.gemini/antigravity-cli`).
- Incremental SQLite schema v1 (`~/agy-session-info.sqlite3`) with STRICT
  tables, stable keys, and FTS5/BM25 contentless-delete search across user
  messages, agent replies, `run_command` commands, and command outputs.
- Read-only metadata enrichment from `conversation_summaries.db` (including
  `raw_summary` protobuf decoding for workspace path, git branch, and
  repository), `annotations/*.pbtxt`, and `history.jsonl`, with lightweight
  metadata sync for unchanged transcripts.
- Full positional 1:1 pairing of parallel `run_command` tool calls with
  `GENERIC` results, preserving `step-<step_index>` call IDs and UTC
  `called_at` / `result_at` timestamps.
- Selector TUI with `Modified | Path | Branch | Repository | Title` columns,
  header sort and column filters (`s`, `c`), full metadata popup (`i`),
  `y` resume command copy (`cd '<cwd>' && agy --resume <id>`), and `p` parent
  navigation for subsessions.
- Replay TUI with `e` exec toggle, `/` live filter with match highlighting and
  `n`/`N` navigation, and UTC `YYYY-mm-dd HH:mm` timestamps.
