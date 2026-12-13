# Manual

This manual contains the detailed operational contract for `select-agy-session`.
Start with the [README](README.md) for installation and everyday workflow.

## Selector

The selector refreshes `~/agy-session-info.sqlite3` from
`~/.gemini/antigravity-cli` unless `--no-refresh` is given. `--record-command`
and `--replay-command` are compatibility overrides: each is an executable path,
not a shell command.

```text
--db PATH
--record-command COMMAND
--replay-command COMMAND
--no-refresh
--quick-check
--include-subsessions
--include-empty-messages
--include-exec
--print-path
-h, --help
-V, --version
```

### Controls

| Key | Action |
| --- | --- |
| `j` / `k`, Up / Down | Move the selected session or scroll the focused message. |
| `d` / `u`, PageDown / PageUp | Move or scroll by half a pane. |
| `g` / `G`, Home / End | Go to the first or last session/message position. |
| `Tab` | Switch focus; while searching, cycle the search target. |
| `h` / `l`, Left / Right | Horizontally scroll session metadata. |
| `0` | Reset metadata horizontal scroll. |
| `/` | Start a search. |
| `s` | Focus the header row to sort or filter by column. |
| `c` | Clear every column filter and the sort, keeping the global search. |
| `i` | Show full metadata for the selected session; `j`/`k`/`d`/`u`/`g`/`G` scroll, `e` toggles exec visibility, `i`/`Esc`/`q` close. |
| `e` | Toggle initial `run_command` visibility for the next replay. |
| `Enter` | Replay the selected session. |
| `y` | Copy `cd '<cwd>' && agy --resume <conversation-id>`. |
| `p` | Select the parent session of a subsession. |
| `?` | Open help. |
| `Esc` | Clear search, then column filters, then sort; quit when none is active. Leaves search, help, or the header first. |
| `q`, Ctrl-C | Quit. |

A header row names the columns: `Modified | Path | Branch | Repository | Title`;
a missing value is shown as `-`. `Modified` is when the transcript file was last
written, as ISO 8601 UTC to the minute (`2026-12-13T07:20Z`). The list is
ordered by it, newest first. `Path` and `Branch` drop their start with `…` so
the last segments stay visible; `Title` remains unshortened and can be scrolled
horizontally.

### Resume command

`y` copies a command for a POSIX shell. The working directory comes from
`conversation_summaries.db` and is single-quoted (`'` becomes `'\''`). When the
session has no recorded `cwd`, the command is `agy --resume <conversation-id>`.
On a subsession (`-`), `y` copies the command of its parent main session.

## Search

The `any` search is case-insensitive all-term substring matching across the
first message, title, agent type, cwd, repository, branch, timestamp, and date.
Content search uses persistent FTS5/BM25 indexes over normalized user messages,
agent messages, `run_command` commands, and command outputs.

Use `Tab` during a search to choose `any`, `content:all`, `content:user`,
`content:agent`, or `content:exec`. Bare terms use AND and token-prefix
matching; `"exact phrase"` matches a phrase; whitespace-delimited `|` separates
OR groups.

## Sort and column filters

`s` focuses the header row.

| Key | Action |
| --- | --- |
| `1`-`5` | Focus Modified, Path, Branch, Repository, or Title. |
| `h` / `l`, Left / Right | Focus the previous or next column. |
| `Enter` | Sort by the column: descending, ascending, then default order. |
| `/` | Filter the column (not Modified). |
| `c` | Clear every column filter and the sort; keeps the global search. |

## Index

```bash
select-agy-session index
select-agy-session index --output /tmp/agy.sqlite3
select-agy-session index --sessions-root ~/.gemini/antigravity-cli
select-agy-session index --rebuild
```

The indexer reads `<root>/brain/<id>/.system_generated/logs/transcript_full.jsonl`
(falling back to `transcript.jsonl` if `transcript_full.jsonl` does not exist)
and enriches session metadata read-only from `<root>/conversation_summaries.db`,
`<root>/annotations/<id>.pbtxt`, and `<root>/history.jsonl`.

### Execution events

Each `run_command` call in `PLANNER_RESPONSE.tool_calls` is paired positionally
with the corresponding `GENERIC` step that follows it:

- `event_index`: `line_number * 1024 + call_idx` so parallel `run_command` calls
  in the same turn are all preserved with stable `exec_key`s.
- `call_id`: `step-<generic.step_index>` (matching AGY hook `stepIdx` for
  cross-tool joins such as `xr`).
- `called_at` / `result_at`: UTC RFC 3339 timestamps parsed from `Created At:`
  and `Completed At:` headers in `GENERIC.content` (falling back to record
  `created_at`).

## Replay

```bash
select-agy-session replay transcript_full.jsonl
select-agy-session replay --include-exec transcript_full.jsonl
cat transcript_full.jsonl | select-agy-session replay -
```

Replay shows extracted `USER_INPUT` prompts (`<USER_REQUEST>`), visible
`PLANNER_RESPONSE` text replies (`thinking` is omitted), and `run_command`
executions with their output (`e` toggles visibility). Each timeline row ends
with its UTC timestamp as `YYYY-mm-dd HH:mm`.

| Key | Action |
| --- | --- |
| `j` / `k`, Up / Down | Move timeline selection or scroll detail. |
| `d` / `u`, PageDown / PageUp | Move or scroll by half a pane. |
| `g` / `G`, Home / End | First/last timeline entry or detail top/bottom. |
| `1` / `2` / `f` | Toggle timeline / detail / focused fullscreen. |
| `e` | Toggle `run_command` execution entries. |
| `y` | Copy detail text when detail is focused. |
| `/` | Filter timeline while typing and highlight matches. |
| `n` / `N` | Jump to next / previous match in focused detail pane. |
| `?`, `q`, Ctrl-C, Esc | Help and exit controls. |
