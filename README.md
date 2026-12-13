# AGY Session Selector

A local TUI for indexing, finding, and replaying Google Antigravity CLI (`agy`)
sessions. It reads `~/.gemini/antigravity-cli`, keeps a local SQLite FTS5 search
index, and replays selected JSONL transcripts without uploading session data.

It brings the [claude-session-selector](https://github.com/widehyo1/claude-session-selector)
0.3.3 UX (ported from
[codex-session-selector](https://github.com/widehyo1/codex-session-selector))
to `agy` transcripts and metadata.

## Quickstart

Install the single executable, then open the selector:

```bash
./install-bundle.sh
select-agy-session
```

The first run builds `~/agy-session-info.sqlite3` from
`~/.gemini/antigravity-cli`. Select a row with `Enter`; the replay closes back
into the selector with its search and selection intact. Press `y` to copy the
command that resumes the selected session.

Verify an installed version:

```bash
select-agy-session --version
```

## Daily use

```bash
# Open the selector and refresh its default local index.
select-agy-session

# Show subagent conversations and sessions without a typed prompt.
select-agy-session --include-subsessions --include-empty-messages

# Use a different index file or leave it unchanged.
select-agy-session --db /tmp/agy-sessions.sqlite3
select-agy-session --no-refresh

# Replay one transcript directly.
select-agy-session replay ~/.gemini/antigravity-cli/brain/<conversation-id>/.system_generated/logs/transcript_full.jsonl

# Start replay with run_command execution entries visible.
select-agy-session --include-exec
```

Each row shows when the transcript was last modified, the working directory,
git branch, repository, and session title, newest first. Press `/` to search,
`Tab` to select `any` or a content scope, `s` to sort or filter by a header
column, `i` to inspect full metadata, and `e` to choose whether the next replay
shows `run_command` executions.

- `y` copies `cd '<cwd>' && agy --resume <conversation-id>`.
- With `--include-subsessions`, rows are labelled `+` (main) or `-` (sub). On a
  `-` row, `p` selects its parent session and `y` copies the parent's resume
  command.

See the [manual](MANUAL.md) for every key binding and the FTS query syntax.

## How it works

```text
~/.gemini/antigravity-cli/
  ├── brain/<id>/.system_generated/logs/transcript_full.jsonl
  ├── conversation_summaries.db  (title, workspace/git metadata, parent links)
  └── annotations/<id>.pbtxt     (title fallback)
          │
          ▼
~/agy-session-info.sqlite3  ->  selector / replay
```

- Refreshing is incremental: unchanged JSONL files are not reparsed, while
  metadata updates in `conversation_summaries.db` (such as renamed titles) are
  synced cleanly without reparsing transcripts.
- The index stores sessions, user and agent messages, and `run_command`
  executions with their output, `step-<step_index>` call IDs, and UTC
  `called_at` / `result_at` timestamps extracted from the transcript.
- Subsessions and sessions without a typed first prompt are stored but hidden by
  default; the corresponding selector options reveal them.
- All index writes are transactional. Replay reads the selected JSONL directly.
- Everything runs locally with no hosted service or upload path.

## Commands

| Command | Purpose |
| --- | --- |
| `select-agy-session` | Refresh and open the session selector. |
| `select-agy-session index` | Refresh or rebuild the local SQLite index. |
| `select-agy-session replay [PATH]` | Replay a JSONL file, or stdin when `PATH` is omitted. |

## Install and development

Building from source requires Rust 1.97 or newer. `./install-bundle.sh`
installs to `~/.local/bin`; set `AGY_CLI_BIN_DIR` to choose another directory,
or run `cargo install --path .`.

For contributors, enable the repository hook and run the quality gate:

```bash
scripts/install-git-hooks.sh
scripts/check-before-commit.sh
```

## Project

- [Manual](MANUAL.md)
- [Changelog](CHANGELOG.md)
- [License](LICENSE)
