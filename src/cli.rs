use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliAction {
    Run(Command),
    PrintHelp(HelpTopic),
    PrintVersion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelpTopic {
    Root,
    Index,
    Replay,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    Select(SelectOptions),
    Index(IndexOptions),
    Replay(ReplayOptions),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectOptions {
    pub db: PathBuf,
    pub refresh: bool,
    pub quick_check: bool,
    pub print_path: bool,
    pub include_subsessions: bool,
    pub include_empty_messages: bool,
    pub include_exec: bool,
    pub record_command: Option<String>,
    pub replay_command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexOptions {
    pub output: PathBuf,
    pub sessions_root: PathBuf,
    pub rebuild: bool,
    pub quick_check: bool,
    pub include_subsessions: bool,
    pub include_empty_messages: bool,
    pub include_exec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplayOptions {
    pub input: Option<PathBuf>,
    pub include_exec: bool,
}

impl SelectOptions {
    pub(crate) fn defaults() -> Result<Self> {
        Ok(Self {
            db: home_dir()?.join("agy-session-info.sqlite3"),
            refresh: true,
            quick_check: false,
            print_path: false,
            include_subsessions: false,
            include_empty_messages: false,
            include_exec: false,
            record_command: None,
            replay_command: None,
        })
    }
}

impl IndexOptions {
    pub(crate) fn defaults() -> Result<Self> {
        let home = home_dir()?;
        Ok(Self {
            output: home.join("agy-session-info.sqlite3"),
            sessions_root: home.join(".gemini").join("antigravity-cli"),
            rebuild: false,
            quick_check: false,
            include_subsessions: false,
            include_empty_messages: false,
            include_exec: false,
        })
    }
}

impl ReplayOptions {
    pub(crate) fn defaults() -> Self {
        Self {
            input: None,
            include_exec: false,
        }
    }
}

pub(crate) fn parse_args(mut args: impl Iterator<Item = String>) -> Result<CliAction> {
    let Some(first) = args.next() else {
        return Ok(CliAction::Run(Command::Select(SelectOptions::defaults()?)));
    };

    match first.as_str() {
        "index" => parse_index_args(args),
        "replay" => parse_replay_args(args),
        "-h" | "--help" => Ok(CliAction::PrintHelp(HelpTopic::Root)),
        "-V" | "--version" => Ok(CliAction::PrintVersion),
        _ => parse_select_args(std::iter::once(first).chain(args)),
    }
}

fn parse_select_args(args: impl Iterator<Item = String>) -> Result<CliAction> {
    let mut options = SelectOptions::defaults()?;
    let mut args = args.peekable();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db" => {
                options.db = expand_home(&required_value(&mut args, &arg, "path")?)?;
            }
            "--record-command" => {
                options.record_command = Some(required_value(&mut args, &arg, "command")?);
            }
            "--replay-command" => {
                options.replay_command = Some(required_value(&mut args, &arg, "command")?);
            }
            "--no-refresh" => options.refresh = false,
            "--quick-check" => options.quick_check = true,
            "--print-path" => options.print_path = true,
            "--include-subsessions" => options.include_subsessions = true,
            "--include-empty-messages" => options.include_empty_messages = true,
            "--include-exec" => options.include_exec = true,
            "-h" | "--help" => return Ok(CliAction::PrintHelp(HelpTopic::Root)),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            _ => bail!("unknown argument: {arg}"),
        }
    }

    if options.quick_check && (!options.refresh || options.record_command.is_some()) {
        bail!(
            "--quick-check requires the internal index refresh; cannot combine with --no-refresh or --record-command"
        );
    }
    Ok(CliAction::Run(Command::Select(options)))
}

fn parse_index_args(mut args: impl Iterator<Item = String>) -> Result<CliAction> {
    let mut options = IndexOptions::defaults()?;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-o" | "--output" => {
                options.output = expand_home(&required_value(&mut args, &arg, "path")?)?;
            }
            "--sessions-root" => {
                options.sessions_root = expand_home(&required_value(&mut args, &arg, "path")?)?;
            }
            "--rebuild" => options.rebuild = true,
            "--quick-check" => options.quick_check = true,
            "--include-subsessions" => options.include_subsessions = true,
            "--include-empty-messages" => options.include_empty_messages = true,
            "--include-exec" => options.include_exec = true,
            "-h" | "--help" => return Ok(CliAction::PrintHelp(HelpTopic::Index)),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            _ => bail!("unknown index argument: {arg}"),
        }
    }

    Ok(CliAction::Run(Command::Index(options)))
}

fn parse_replay_args(args: impl Iterator<Item = String>) -> Result<CliAction> {
    let mut options = ReplayOptions::defaults();

    for arg in args {
        match arg.as_str() {
            "--include-exec" => options.include_exec = true,
            "-h" | "--help" => return Ok(CliAction::PrintHelp(HelpTopic::Replay)),
            "-V" | "--version" => return Ok(CliAction::PrintVersion),
            "-" => set_replay_input(&mut options, PathBuf::from("-"))?,
            _ if arg.starts_with('-') => bail!("unknown replay argument: {arg}"),
            _ => set_replay_input(&mut options, PathBuf::from(arg))?,
        }
    }

    Ok(CliAction::Run(Command::Replay(options)))
}

fn set_replay_input(options: &mut ReplayOptions, input: PathBuf) -> Result<()> {
    if options.input.replace(input).is_some() {
        bail!("only one input path may be provided");
    }
    Ok(())
}

fn required_value(
    args: &mut impl Iterator<Item = String>,
    option: &str,
    noun: &str,
) -> Result<String> {
    args.next()
        .ok_or_else(|| anyhow!("{option} requires a {noun}"))
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))
}

fn expand_home(value: &str) -> Result<PathBuf> {
    if value == "~" {
        return home_dir();
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return Ok(home_dir()?.join(rest));
    }
    Ok(PathBuf::from(value))
}

pub(crate) fn help_text(topic: HelpTopic) -> String {
    match topic {
        HelpTopic::Root => root_help(),
        HelpTopic::Index => index_help(),
        HelpTopic::Replay => replay_help(),
    }
}

fn root_help() -> String {
    format!(
        "\
select-agy-session {version}

Open a TUI for choosing a local Antigravity CLI (agy) session and replaying its JSONL timeline.

Usage:
  select-agy-session [SELECTOR_OPTIONS]
  select-agy-session index [INDEX_OPTIONS]
  select-agy-session replay [REPLAY_OPTIONS] [PATH|-]

Commands:
  index                          Build the SQLite session index
  replay                         Replay one JSONL/JSON session

Selector options:
      --db PATH                  SQLite index path
                                 default: ~/agy-session-info.sqlite3
      --record-command COMMAND   Optional external recorder override
                                 default: internal indexer
      --replay-command COMMAND   Optional external replay override
                                 default: internal replay
      --no-refresh               Do not refresh the SQLite index before opening
      --quick-check              Run SQLite quick_check even when sources are unchanged
      --include-subsessions      Show subsessions from the canonical index
      --include-empty-messages   Show sessions without a non-empty first message
      --include-exec             Initially show exec records in replay
      --print-path               Print the selected JSONL path instead of replaying
  -h, --help                     Show this help
  -V, --version                  Show version

Keys:
  Enter                          replay selected session, then return here
  /                              interactive search
  Tab                            switch pane focus; while searching, cycle any/content scope
  s                              focus the header: 1-5/h/l column, Enter sort, / column filter
  c                              clear column filters and sort
  j/k or Up/Down                 move selection or scroll the focused message by one line
  d/u or Page keys               move selection or scroll the focused pane by half its height
  g/G or Home/End                first/last selection or message top/bottom (last line visible)
  h/l or Left/Right              horizontal scroll session metadata
  0                              reset horizontal scroll
  e                              toggle exec entries for replay
  y                              copy `cd <cwd> && agy --resume <id>` to clipboard
                                 (a subsession copies its parent session's command)
  p                              select the parent session of a subsession
  ?                              show help
  q, Ctrl-C                      quit
  Esc                            clear search, filters, sort, then quit; cancel search or leave help",
        version = env!("CARGO_PKG_VERSION")
    )
}

fn index_help() -> String {
    format!(
        "\
select-agy-session {version}

Build a SQLite index from local Antigravity CLI (agy) session transcripts.

Usage:
  select-agy-session index [INDEX_OPTIONS]

Options:
  -o, --output PATH              SQLite output path
                                 default: ~/agy-session-info.sqlite3
      --sessions-root PATH       Antigravity CLI data directory
                                 default: ~/.gemini/antigravity-cli
      --include-subsessions      Compatibility option; canonical index always stores subsessions
      --include-empty-messages   Compatibility option; canonical index always stores empty messages
      --include-exec             Compatibility option; canonical index always stores exec events
      --rebuild                  Ignore fingerprints and rebuild the canonical index
      --quick-check              Run SQLite quick_check even when sources are unchanged
  -h, --help                     Show this help
  -V, --version                  Show version

The canonical index always stores all valid sessions and exec events. Selector
visibility is controlled by selector options rather than index contents.",
        version = env!("CARGO_PKG_VERSION")
    )
}

fn replay_help() -> String {
    format!(
        "\
select-agy-session {version}

Replay an Antigravity CLI (agy) session transcript in a terminal UI.

Usage:
  select-agy-session replay [REPLAY_OPTIONS] [PATH|-]

Options:
      --include-exec     Initially show command execution records
                         default: hidden; press e to toggle
  -h, --help             Show this help
  -V, --version          Show version

Input:
  PATH    Raw agy transcript JSONL file or a JSON array of records
  -       Read JSONL/JSON from stdin
  omitted Read JSONL/JSON from stdin

Keys:
  Tab                switch focus between timeline/detail
  j/k or Up/Down     move or scroll, depending on focus
  d/u or Page keys   half-pane move or scroll
  g/G or Home/End    first/last event or detail top/bottom (last line visible)
  1/2/f              fullscreen controls
  /                  filter timeline while typing
  n/N                jump to next/previous match in detail
  e                  toggle command execution entries
  y                  copy detail pane when detail is focused
  q, Ctrl-C          quit
  Esc                leave fullscreen, clear filter, or quit",
        version = env!("CARGO_PKG_VERSION")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings<'a>(values: &'a [&'a str]) -> impl Iterator<Item = String> + 'a {
        values.iter().map(|value| (*value).to_owned())
    }

    #[test]
    fn no_args_defaults_to_selector() {
        let action = parse_args(std::iter::empty()).unwrap();
        let CliAction::Run(Command::Select(options)) = action else {
            panic!("expected selector");
        };
        assert!(options.refresh);
        assert!(!options.quick_check);
        assert!(!options.print_path);
        assert!(!options.include_subsessions);
        assert!(!options.include_empty_messages);
        assert!(!options.include_exec);
        assert!(options.db.ends_with("agy-session-info.sqlite3"));
    }

    #[test]
    fn index_defaults_point_to_antigravity_cli_dir() {
        let CliAction::Run(Command::Index(options)) = parse_args(strings(&["index"])).unwrap()
        else {
            panic!("expected index");
        };
        assert!(options.output.ends_with("agy-session-info.sqlite3"));
        assert!(options.sessions_root.ends_with(".gemini/antigravity-cli"));
    }

    #[test]
    fn quick_check_rejects_incompatible_flags() {
        assert!(parse_args(strings(&["--quick-check", "--no-refresh"])).is_err());
        assert!(parse_args(strings(&["--record-command", "recorder", "--quick-check"])).is_err());
    }

    #[test]
    fn help_texts_describe_agy_commands_and_keys() {
        let root = help_text(HelpTopic::Root);
        assert!(root.contains("select-agy-session index"));
        assert!(root.contains("select-agy-session replay"));
        assert!(root.contains("copy `cd <cwd> && agy --resume <id>` to clipboard"));
        assert!(root.contains("p                              select the parent session"));
        assert!(!root.ends_with('\n'));

        let index = help_text(HelpTopic::Index);
        assert!(index.contains("~/.gemini/antigravity-cli"));

        let replay = help_text(HelpTopic::Replay);
        assert!(replay.contains("[PATH|-]"));
        assert!(replay.contains("e                  toggle command execution entries"));
    }
}
