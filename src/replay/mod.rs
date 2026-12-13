use std::{collections::VecDeque, io::Read, path::Path, time::Duration};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap},
};
use serde_json::Value;

use crate::{
    cli::ReplayOptions,
    session_event::{self, MessageRole},
    terminal,
    ui::{bottom_scroll_offset, fit_width, half_page_height, pane_content_area},
    ui_state::ExecVisibility,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    User,
    Agent,
    Exec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneFocus {
    Timeline,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fullscreen {
    None,
    Timeline,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Search,
}

const DETAIL_HEADER_LINES: usize = 3;
const MATCH_SCROLL_MARGIN: usize = 2;
const TIMELINE_SUMMARY_CHARS: usize = 113;
// Highlight symbol, kind label, and " #0000 " come before the summary.
const TIMELINE_PREFIX_WIDTH: usize = 2 + 5 + 7;
const TIMELINE_TIME_WIDTH: usize = "YYYY-mm-dd HH:mm".len();

#[derive(Debug, Clone)]
struct Entry {
    kind: EntryKind,
    summary: String,
    detail: String,
    // The record timestamp as `YYYY-mm-dd HH:mm` (UTC).
    time: Option<String>,
}

struct ReplayApp {
    all_entries: Vec<Entry>,
    visible_indices: Vec<usize>,
    // Position of each visible entry in the exec-filtered list, so numbers survive a search.
    display_numbers: Vec<usize>,
    list_state: ListState,
    detail_scroll: u16,
    timeline_page_height: u16,
    detail_page_height: u16,
    detail_width: u16,
    detail_max_scroll: u16,
    mode: Mode,
    query: String,
    // Selection to fall back to when a search leaves nothing selected.
    search_anchor: Option<usize>,
    // (all_index, match index) of the match `n`/`N` last moved to.
    detail_match: Option<(usize, usize)>,
    focus: PaneFocus,
    fullscreen: Fullscreen,
    show_help: bool,
    exec_visibility: ExecVisibility,
    status: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayControl {
    Continue,
    Quit,
}

impl ReplayApp {
    fn new(all_entries: Vec<Entry>, exec_visibility: ExecVisibility) -> Self {
        let (visible_indices, display_numbers) = filter_entries(&all_entries, exec_visibility, &[]);
        let mut list_state = ListState::default();
        if !visible_indices.is_empty() {
            list_state.select(Some(0));
        }

        Self {
            all_entries,
            visible_indices,
            display_numbers,
            list_state,
            detail_scroll: 0,
            timeline_page_height: 1,
            detail_page_height: 1,
            detail_width: 1,
            detail_max_scroll: 0,
            mode: Mode::Normal,
            query: String::new(),
            search_anchor: None,
            detail_match: None,
            focus: PaneFocus::Timeline,
            fullscreen: Fullscreen::None,
            show_help: false,
            exec_visibility,
            status: None,
        }
    }

    fn selected_visible_index(&self) -> Option<usize> {
        self.list_state.selected()
    }

    fn selected_all_index(&self) -> Option<usize> {
        self.selected_visible_index()
            .and_then(|index| self.visible_indices.get(index))
            .copied()
    }

    fn selected_entry(&self) -> Option<(usize, &Entry)> {
        let visible_index = self.selected_visible_index()?;
        let all_index = *self.visible_indices.get(visible_index)?;
        let number = *self.display_numbers.get(visible_index)?;
        self.all_entries.get(all_index).map(|entry| (number, entry))
    }

    fn rebuild_visible_indices(&mut self, previous_all_index: Option<usize>) {
        (self.visible_indices, self.display_numbers) = filter_entries(
            &self.all_entries,
            self.exec_visibility,
            &query_terms(&self.query),
        );

        if self.visible_indices.is_empty() {
            self.list_state.select(None);
            return;
        }

        let selected_visible_index = previous_all_index
            .and_then(|all_index| {
                self.visible_indices
                    .iter()
                    .position(|candidate| *candidate == all_index)
            })
            .or_else(|| {
                previous_all_index.and_then(|all_index| {
                    self.visible_indices
                        .iter()
                        .position(|candidate| *candidate > all_index)
                })
            })
            .or_else(|| previous_all_index.map(|_| self.visible_indices.len() - 1))
            .unwrap_or(0);

        self.list_state.select(Some(selected_visible_index));
    }

    fn toggle_exec_visibility(&mut self) {
        let previous_all_index = self.selected_all_index().or(self.search_anchor);
        self.exec_visibility.toggle();
        self.rebuild_visible_indices(previous_all_index);
        self.detail_scroll = 0;
        self.detail_match = None;
        self.status = None;
    }

    fn start_search(&mut self) {
        self.search_anchor = self.selected_all_index().or(self.search_anchor);
        self.mode = Mode::Search;
        self.status = None;
    }

    // Keeps the selected entry when it still matches; the detail scroll follows the entry.
    fn refresh_filter(&mut self) {
        let before = self.selected_all_index();
        self.rebuild_visible_indices(before.or(self.search_anchor));
        if self.selected_all_index() != before {
            self.detail_scroll = 0;
        }
        self.detail_match = None;
        self.status = None;
    }

    fn clear_filter(&mut self) {
        self.query.clear();
        self.mode = Mode::Normal;
        self.refresh_filter();
    }

    fn jump_to_match(&mut self, forward: bool) {
        let terms = query_terms(&self.query);
        if terms.is_empty() {
            self.status = Some("no active search".to_string());
            return;
        }
        let Some(all_index) = self.selected_all_index() else {
            return;
        };
        let Some((number, entry)) = self.selected_entry() else {
            return;
        };

        let match_lines = detail_match_lines(entry, &terms);
        let count = match_lines.len();
        if count == 0 {
            self.status = Some("no match in this entry".to_string());
            return;
        }

        let current = self
            .detail_match
            .filter(|(entry_index, _)| *entry_index == all_index)
            .map(|(_, match_index)| match_index);
        let target = match (current, forward) {
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
            (None, true) => 0,
            (None, false) => count - 1,
        };
        let row = detail_row_of_line(entry, number, match_lines[target], self.detail_width);

        self.detail_scroll = row
            .saturating_sub(MATCH_SCROLL_MARGIN)
            .min(usize::from(self.detail_max_scroll)) as u16;
        self.detail_match = Some((all_index, target));
        self.status = Some(format!("match {}/{count}", target + 1));
    }

    fn next(&mut self) {
        if self.visible_indices.is_empty() {
            return;
        }

        let next = match self.selected_visible_index() {
            Some(i) if i + 1 < self.visible_indices.len() => i + 1,
            _ => 0,
        };

        self.list_state.select(Some(next));
        self.detail_scroll = 0;
        self.status = None;
    }

    fn previous(&mut self) {
        if self.visible_indices.is_empty() {
            return;
        }

        let previous = match self.selected_visible_index() {
            Some(0) | None => self.visible_indices.len() - 1,
            Some(i) => i - 1,
        };

        self.list_state.select(Some(previous));
        self.detail_scroll = 0;
        self.status = None;
    }

    fn detail_page_down(&mut self) {
        self.detail_scroll = self
            .detail_scroll
            .saturating_add(half_page_height(self.detail_page_height))
            .min(self.detail_max_scroll);
        self.status = None;
    }

    fn detail_page_up(&mut self) {
        self.detail_scroll = self
            .detail_scroll
            .saturating_sub(half_page_height(self.detail_page_height));
        self.status = None;
    }

    fn detail_line_down(&mut self) {
        self.detail_scroll = self
            .detail_scroll
            .saturating_add(1)
            .min(self.detail_max_scroll);
        self.status = None;
    }

    fn detail_line_up(&mut self) {
        self.detail_scroll = self.detail_scroll.saturating_sub(1);
        self.status = None;
    }

    fn toggle_focus(&mut self) {
        self.focus = match self.focus {
            PaneFocus::Timeline => PaneFocus::Detail,
            PaneFocus::Detail => PaneFocus::Timeline,
        };
        self.status = None;
    }

    fn toggle_timeline_fullscreen(&mut self) {
        if self.fullscreen == Fullscreen::Timeline {
            self.fullscreen = Fullscreen::None;
        } else {
            self.focus = PaneFocus::Timeline;
            self.fullscreen = Fullscreen::Timeline;
        }
        self.status = None;
    }

    fn toggle_detail_fullscreen(&mut self) {
        if self.fullscreen == Fullscreen::Detail {
            self.fullscreen = Fullscreen::None;
        } else {
            self.focus = PaneFocus::Detail;
            self.fullscreen = Fullscreen::Detail;
        }
        self.status = None;
    }

    fn exit_fullscreen(&mut self) {
        self.fullscreen = Fullscreen::None;
        self.status = None;
    }

    fn selected_detail_string(&self) -> Option<String> {
        let (visible_index, entry) = self.selected_entry()?;

        Some(format!(
            "{}\n\n{}",
            display_title(visible_index, entry),
            entry.detail
        ))
    }

    fn copy_detail_to_clipboard(&mut self) {
        let Some(text) = self.selected_detail_string() else {
            self.status = Some("nothing to copy".to_string());
            return;
        };

        match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)) {
            Ok(()) => {
                self.status = Some("copied detail pane to clipboard".to_string());
            }
            Err(err) => {
                self.status = Some(format!("clipboard copy failed: {err}"));
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> ReplayControl {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return ReplayControl::Quit;
        }

        if self.show_help {
            match key.code {
                KeyCode::Esc | KeyCode::Char('?') => self.show_help = false,
                KeyCode::Char('q') => return ReplayControl::Quit,
                _ => {}
            }
            return ReplayControl::Continue;
        }

        if self.mode == Mode::Search {
            match key.code {
                KeyCode::Esc => self.clear_filter(),
                KeyCode::Enter => self.mode = Mode::Normal,
                KeyCode::Backspace => {
                    self.query.pop();
                    self.refresh_filter();
                }
                KeyCode::Char(ch) => {
                    self.query.push(ch);
                    self.refresh_filter();
                }
                _ => {}
            }
            return ReplayControl::Continue;
        }

        match key.code {
            KeyCode::Char('q') => ReplayControl::Quit,
            KeyCode::Esc => {
                if self.fullscreen != Fullscreen::None {
                    self.exit_fullscreen();
                    ReplayControl::Continue
                } else if !self.query.is_empty() {
                    self.clear_filter();
                    ReplayControl::Continue
                } else {
                    ReplayControl::Quit
                }
            }
            KeyCode::Char('/') => {
                self.start_search();
                ReplayControl::Continue
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                if self.focus == PaneFocus::Detail {
                    self.jump_to_match(key.code == KeyCode::Char('n'));
                }
                ReplayControl::Continue
            }
            KeyCode::Char('e') if key.modifiers.is_empty() => {
                self.toggle_exec_visibility();
                ReplayControl::Continue
            }
            KeyCode::Tab => {
                self.toggle_focus();
                ReplayControl::Continue
            }
            KeyCode::Char('1') => {
                self.toggle_timeline_fullscreen();
                ReplayControl::Continue
            }
            KeyCode::Char('2') => {
                self.toggle_detail_fullscreen();
                ReplayControl::Continue
            }
            KeyCode::Char('f') => {
                match self.focus {
                    PaneFocus::Timeline => self.toggle_timeline_fullscreen(),
                    PaneFocus::Detail => self.toggle_detail_fullscreen(),
                }
                ReplayControl::Continue
            }
            KeyCode::Char('y') => {
                if self.focus == PaneFocus::Detail || self.fullscreen == Fullscreen::Detail {
                    self.copy_detail_to_clipboard();
                }
                ReplayControl::Continue
            }
            KeyCode::Char('j') | KeyCode::Down => {
                match self.focus {
                    PaneFocus::Timeline => self.next(),
                    PaneFocus::Detail => self.detail_line_down(),
                }
                ReplayControl::Continue
            }
            KeyCode::Char('k') | KeyCode::Up => {
                match self.focus {
                    PaneFocus::Timeline => self.previous(),
                    PaneFocus::Detail => self.detail_line_up(),
                }
                ReplayControl::Continue
            }
            KeyCode::Char('d') | KeyCode::PageDown => {
                match self.focus {
                    PaneFocus::Timeline => {
                        for _ in 0..half_page_height(self.timeline_page_height) {
                            self.next();
                        }
                    }
                    PaneFocus::Detail => self.detail_page_down(),
                }
                ReplayControl::Continue
            }
            KeyCode::Char('u') | KeyCode::PageUp => {
                match self.focus {
                    PaneFocus::Timeline => {
                        for _ in 0..half_page_height(self.timeline_page_height) {
                            self.previous();
                        }
                    }
                    PaneFocus::Detail => self.detail_page_up(),
                }
                ReplayControl::Continue
            }
            KeyCode::Char('g') | KeyCode::Home => {
                match self.focus {
                    PaneFocus::Timeline => {
                        if !self.visible_indices.is_empty() {
                            self.list_state.select(Some(0));
                            self.detail_scroll = 0;
                        }
                    }
                    PaneFocus::Detail => {
                        self.detail_scroll = 0;
                    }
                }
                self.status = None;
                ReplayControl::Continue
            }
            KeyCode::Char('G') | KeyCode::End => {
                match self.focus {
                    PaneFocus::Timeline => {
                        if !self.visible_indices.is_empty() {
                            self.list_state.select(Some(self.visible_indices.len() - 1));
                            self.detail_scroll = 0;
                        }
                    }
                    PaneFocus::Detail => {
                        self.detail_scroll = self.detail_max_scroll;
                    }
                }
                self.status = None;
                ReplayControl::Continue
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                ReplayControl::Continue
            }
            _ => ReplayControl::Continue,
        }
    }
}

pub(crate) fn run(options: &ReplayOptions) -> Result<ExecVisibility> {
    let input = read_input(options.input.as_deref())?;
    let entries = load_entries_from_str(&input)?;
    let exec_visibility = ExecVisibility::from_include_exec(options.include_exec);

    terminal::with_terminal(|terminal| {
        run_event_loop(terminal, ReplayApp::new(entries, exec_visibility))
    })
}

fn read_input(input: Option<&Path>) -> Result<String> {
    match input {
        Some(path) if path != Path::new("-") => std::fs::read_to_string(path)
            .with_context(|| format!("failed to read {}", path.display())),
        Some(_) | None => {
            let mut stdin = std::io::stdin().lock();
            let input = read_input_from_reader(&mut stdin)?;

            if input.trim().is_empty() {
                anyhow::bail!(
                    "usage: select-agy-session replay <events.json|events.jsonl>\n       jq -c . a.json | select-agy-session replay"
                );
            }

            Ok(input)
        }
    }
}

fn read_input_from_reader(reader: &mut impl Read) -> Result<String> {
    let mut input = String::new();
    reader
        .read_to_string(&mut input)
        .context("failed to read stdin")?;
    Ok(input)
}

fn run_event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    mut app: ReplayApp,
) -> Result<ExecVisibility> {
    loop {
        terminal.draw(|frame| render(frame, &mut app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
        {
            if key.kind != KeyEventKind::Press {
                continue;
            }

            if app.handle_key(key) == ReplayControl::Quit {
                return Ok(app.exec_visibility);
            }
        }
    }
}

fn load_entries_from_str(input: &str) -> Result<Vec<Entry>> {
    let trimmed = input.trim();

    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    Ok(load_entries(parse_json_values(trimmed)?))
}

// Messages come before the run_command calls of the same PLANNER_RESPONSE;
// subsequent GENERIC records attach 1:1 to their calls in positional order.
fn load_entries(values: Vec<Value>) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut pending_calls: VecDeque<Option<(usize, String)>> = VecDeque::new();

    for (line_idx, value) in values.into_iter().enumerate() {
        let time = record_time(&value);
        match value.get("type").and_then(Value::as_str) {
            Some("USER_INPUT") => {
                pending_calls.clear();
                if let Some(message) = session_event::normalize_message_record(&value) {
                    entries.push(Entry {
                        time,
                        ..message_entry(message.role, message.content)
                    });
                }
            }
            Some("PLANNER_RESPONSE") => {
                pending_calls.clear();
                if let Some(message) = session_event::normalize_message_record(&value) {
                    entries.push(Entry {
                        time: time.clone(),
                        ..message_entry(message.role, message.content)
                    });
                }
                for (call_idx, tool_call) in session_event::planner_tool_calls(&value)
                    .into_iter()
                    .enumerate()
                {
                    if tool_call.name == "run_command"
                        && let Some(command) = tool_call.command_line
                    {
                        let call_id = format!("line-{line_idx}-{call_idx}");
                        let entry_idx = entries.len();
                        entries.push(Entry {
                            time: time.clone(),
                            ..run_command_entry(&call_id, &command, "")
                        });
                        pending_calls.push_back(Some((entry_idx, command)));
                    } else {
                        pending_calls.push_back(None);
                    }
                }
            }
            Some("GENERIC") => {
                if let Some(slot) = pending_calls.pop_front()
                    && let Some((entry_idx, command)) = slot
                    && let Some(result) = session_event::parse_generic_result(&value)
                {
                    let call_id = result
                        .step_index
                        .map(|step| format!("step-{step}"))
                        .unwrap_or_else(|| format!("line-{line_idx}"));
                    let updated_time = result
                        .created_at_utc
                        .as_deref()
                        .and_then(format_timeline_time)
                        .or(entries[entry_idx].time.clone());
                    entries[entry_idx] = Entry {
                        time: updated_time,
                        ..run_command_entry(&call_id, &command, &result.output)
                    };
                }
            }
            _ => {
                pending_calls.clear();
            }
        }
    }

    entries
}

fn record_time(value: &Value) -> Option<String> {
    let timestamp = value.get("created_at")?.as_str()?;
    let utc = session_event::rfc3339_to_utc(timestamp)?;
    format_timeline_time(&utc)
}

// `2026-12-13T07:13:17Z` -> `2026-12-13 07:13`
fn format_timeline_time(utc: &str) -> Option<String> {
    let (date, time) = utc.get(..16)?.split_once('T')?;
    (date.len() == 10 && time.len() == 5).then(|| format!("{date} {time}"))
}

fn visible_entry_indices(entries: &[Entry], visibility: ExecVisibility) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(all_index, entry)| {
            let visible = visibility.is_shown() || !matches!(entry.kind, EntryKind::Exec);
            visible.then_some(all_index)
        })
        .collect()
}

fn query_terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

fn entry_matches(entry: &Entry, terms: &[String]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let summary = entry.summary.to_lowercase();
    let detail = entry.detail.to_lowercase();
    terms
        .iter()
        .all(|term| summary.contains(term.as_str()) || detail.contains(term.as_str()))
}

fn filter_entries(
    entries: &[Entry],
    visibility: ExecVisibility,
    terms: &[String],
) -> (Vec<usize>, Vec<usize>) {
    visible_entry_indices(entries, visibility)
        .into_iter()
        .enumerate()
        .filter(|(_, all_index)| entry_matches(&entries[*all_index], terms))
        .map(|(number, all_index)| (all_index, number))
        .unzip()
}

fn match_ranges(text: &str, terms: &[String]) -> Vec<(usize, usize)> {
    if terms.is_empty() {
        return Vec::new();
    }

    let haystack = text.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = terms
        .iter()
        .flat_map(|term| {
            haystack
                .match_indices(term.as_str())
                .map(|(start, matched)| (start, start + matched.len()))
        })
        .collect();
    ranges.sort_unstable();

    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

fn highlight_spans(
    text: &str,
    ranges: &[(usize, usize)],
    style_of: impl Fn(usize) -> Style,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut cursor = 0;

    for (index, &(start, end)) in ranges.iter().enumerate() {
        if start > cursor {
            spans.push(Span::raw(text[cursor..start].to_string()));
        }
        spans.push(Span::styled(text[start..end].to_string(), style_of(index)));
        cursor = end;
    }
    if cursor < text.len() || spans.is_empty() {
        spans.push(Span::raw(text[cursor..].to_string()));
    }

    spans
}

fn detail_match_lines(entry: &Entry, terms: &[String]) -> Vec<usize> {
    entry
        .detail
        .lines()
        .enumerate()
        .flat_map(|(line_index, line)| {
            std::iter::repeat_n(line_index, match_ranges(line, terms).len())
        })
        .collect()
}

fn detail_row_of_line(entry: &Entry, number: usize, line_index: usize, width: u16) -> usize {
    let mut text = detail_text(entry, number, &[], None);
    text.lines.truncate(DETAIL_HEADER_LINES + line_index);
    Paragraph::new(text)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
}

fn parse_json_values(input: &str) -> Result<Vec<Value>> {
    if input.starts_with('[') {
        let values: Vec<Value> = serde_json::from_str(input).context("invalid json array input")?;
        return Ok(values);
    }

    let stream = serde_json::Deserializer::from_str(input).into_iter::<Value>();
    let mut values = Vec::new();
    for value in stream {
        values.push(value.context("invalid json/jsonl stream object")?);
    }
    Ok(values)
}

fn message_entry(role: MessageRole, content: String) -> Entry {
    let (kind, summary) = match role {
        MessageRole::User => (EntryKind::User, "USER"),
        MessageRole::Agent => (EntryKind::Agent, "AGENT"),
    };
    Entry {
        kind,
        summary: summary.to_string(),
        detail: content,
        time: None,
    }
}

fn run_command_entry(call_id: &str, command: &str, output: &str) -> Entry {
    let command_summary = truncate(&command.replace('\n', " "), 80);
    let mut detail = String::new();

    detail.push_str("COMMANDS\n");
    detail.push_str("--------\n");
    detail.push_str(&format!(
        "type: tool_call | name: run_command | call_id: {call_id}\n"
    ));
    detail.push_str("$ ");
    detail.push_str(command);
    detail.push('\n');
    detail.push('\n');
    detail.push_str("OUTPUT\n");
    detail.push_str("------\n");
    detail.push_str(output);

    Entry {
        kind: EntryKind::Exec,
        summary: format!("EXEC {command_summary}"),
        detail,
        time: None,
    }
}

fn display_title(visible_index: usize, entry: &Entry) -> String {
    format!("#{visible_index:04} {}", entry.summary)
}

fn truncate(value: &str, max_chars: usize) -> String {
    let mut chars = value.chars();
    let mut out = String::new();

    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }

    if chars.next().is_some() {
        out.push('…');
    }

    out
}

fn render(frame: &mut Frame, app: &mut ReplayApp) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(frame.area());

    render_header(frame, root[0], app);

    match app.fullscreen {
        Fullscreen::None => {
            let body = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(36), Constraint::Percentage(64)])
                .split(root[1]);

            render_list(frame, body[0], app);
            render_detail(frame, body[1], app);
        }
        Fullscreen::Timeline => {
            render_list(frame, root[1], app);
        }
        Fullscreen::Detail => {
            render_detail(frame, root[1], app);
        }
    }

    render_footer(frame, root[2], app);

    if app.show_help {
        render_help(frame);
    }
}

fn render_header(frame: &mut Frame, area: ratatui::layout::Rect, app: &ReplayApp) {
    let selected = app
        .selected_visible_index()
        .map(|i| format!("{}/{}", i + 1, app.visible_indices.len()))
        .unwrap_or_else(|| "0/0".to_string());
    let query = if app.query.is_empty() {
        String::new()
    } else {
        format!(" | /{}", app.query)
    };

    let header = Line::from(vec![
        Span::styled(
            " Agy Replay ",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(selected, Style::default().fg(Color::Cyan)),
        Span::raw(format!(
            " of {}{query} | exec: {}",
            app.all_entries.len(),
            app.exec_visibility.label()
        )),
    ]);

    frame.render_widget(header, area);
}

fn render_list(frame: &mut Frame, area: ratatui::layout::Rect, app: &mut ReplayApp) {
    let content_width = usize::from(pane_content_area(area).width);
    app.timeline_page_height = pane_content_area(area).height.max(1);
    let summary_width = content_width
        .saturating_sub(TIMELINE_PREFIX_WIDTH + 1 + TIMELINE_TIME_WIDTH)
        .min(TIMELINE_SUMMARY_CHARS + 1);

    let terms = query_terms(&app.query);
    let match_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::UNDERLINED);

    let items: Vec<ListItem> = app
        .visible_indices
        .iter()
        .zip(&app.display_numbers)
        .filter_map(|(all_index, number)| {
            let entry = app.all_entries.get(*all_index)?;
            let style = match entry.kind {
                EntryKind::User => Style::default().fg(Color::Green),
                EntryKind::Agent => Style::default().fg(Color::Blue),
                EntryKind::Exec => Style::default().fg(Color::Yellow),
            };

            let summary = fit_width(
                &truncate(&entry.summary, TIMELINE_SUMMARY_CHARS),
                summary_width,
            );
            let mut spans = vec![
                Span::styled(kind_label(&entry.kind), style.add_modifier(Modifier::BOLD)),
                Span::raw(format!(" #{number:04} ")),
            ];
            spans.extend(highlight_spans(
                &summary,
                &match_ranges(&summary, &terms),
                |_| match_style,
            ));
            spans.push(Span::styled(
                format!(" {}", entry.time.as_deref().unwrap_or("-")),
                Style::default().fg(Color::DarkGray),
            ));

            Some(ListItem::new(Line::from(spans)))
        })
        .collect();

    let focused = app.focus == PaneFocus::Timeline || app.fullscreen == Fullscreen::Timeline;

    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };

    let title = format!(
        " Timeline{}{} ",
        if focused { " [focus]" } else { "" },
        if app.mode == Mode::Search {
            " [search]"
        } else {
            ""
        }
    );

    let list = List::new(items)
        .block(
            Block::new()
                .title(title)
                .borders(Borders::ALL)
                .border_style(border_style),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

    frame.render_stateful_widget(list, area, &mut app.list_state);
}

fn render_detail(frame: &mut Frame, area: ratatui::layout::Rect, app: &mut ReplayApp) {
    let content_area = pane_content_area(area);
    app.detail_page_height = content_area.height.max(1);
    app.detail_width = content_area.width.max(1);

    let Some((number, entry)) = app
        .selected_entry()
        .map(|(number, entry)| (number, entry.clone()))
    else {
        app.detail_max_scroll = 0;
        app.detail_scroll = 0;
        let message = if app.query.is_empty() {
            "No entries"
        } else {
            "No matches"
        };
        let empty =
            Paragraph::new(message).block(Block::new().title(" Detail ").borders(Borders::ALL));
        frame.render_widget(empty, area);
        return;
    };

    let selected_all_index = app.selected_all_index();
    let current_match = app
        .detail_match
        .filter(|(entry_index, _)| Some(*entry_index) == selected_all_index)
        .map(|(_, match_index)| match_index);
    let text = detail_text(&entry, number, &query_terms(&app.query), current_match);

    app.detail_max_scroll = bottom_scroll_offset(
        Paragraph::new(text.clone())
            .wrap(Wrap { trim: false })
            .line_count(content_area.width),
        content_area.height,
    );
    app.detail_scroll = app.detail_scroll.min(app.detail_max_scroll);

    let focused = app.focus == PaneFocus::Detail || app.fullscreen == Fullscreen::Detail;
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };

    let focus_suffix = if focused { " [focus]" } else { "" };
    let fullscreen_suffix = if app.fullscreen == Fullscreen::Detail {
        " [fullscreen]"
    } else {
        ""
    };

    let title = format!(
        " Detail{focus_suffix}{fullscreen_suffix}: {} ",
        display_title(number, &entry)
    );

    let paragraph = Paragraph::new(text)
        .block(
            Block::new()
                .title(title)
                .borders(Borders::ALL)
                .border_style(border_style),
        )
        .wrap(Wrap { trim: false })
        .scroll((app.detail_scroll, 0));

    frame.render_widget(paragraph, area);
}

fn detail_text(
    entry: &Entry,
    visible_index: usize,
    terms: &[String],
    current: Option<usize>,
) -> Text<'static> {
    let match_style = Style::default().fg(Color::Black).bg(Color::Yellow);
    let current_style = Style::default()
        .fg(Color::Black)
        .bg(Color::LightMagenta)
        .add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    let mut match_count = 0;

    lines.push(Line::from(vec![
        Span::styled("index: ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(visible_index.to_string()),
    ]));

    lines.push(Line::from(vec![
        Span::styled("kind:  ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(kind_label(&entry.kind)),
    ]));

    lines.push(Line::raw(""));

    for line in entry.detail.lines() {
        let ranges = match_ranges(line, terms);
        lines.push(Line::from(highlight_spans(line, &ranges, |index| {
            if current == Some(match_count + index) {
                current_style
            } else {
                match_style
            }
        })));
        match_count += ranges.len();
    }

    Text::from(lines)
}

fn kind_label(kind: &EntryKind) -> &'static str {
    match kind {
        EntryKind::User => "USER ",
        EntryKind::Agent => "AGENT",
        EntryKind::Exec => "EXEC ",
    }
}

fn render_footer(frame: &mut Frame, area: ratatui::layout::Rect, app: &ReplayApp) {
    let focus = match app.focus {
        PaneFocus::Timeline => "timeline",
        PaneFocus::Detail => "detail",
    };

    let fullscreen = match app.fullscreen {
        Fullscreen::None => "",
        Fullscreen::Timeline => " | fullscreen: timeline",
        Fullscreen::Detail => " | fullscreen: detail",
    };

    let status = app
        .status
        .as_deref()
        .map(|s| format!(" | {s}"))
        .unwrap_or_default();

    if app.mode == Mode::Search {
        let footer = Line::from(vec![
            Span::raw(" search: "),
            Span::styled(app.query.clone(), Style::default().fg(Color::Yellow)),
            Span::raw("  | Enter keep filter  Esc clear filter "),
        ])
        .gray();
        frame.render_widget(footer, area);
        return;
    }

    let footer = Line::from(vec![
        Span::raw(format!(" focus: {focus}{fullscreen}{status} ")),
        Span::raw(" | / search "),
        Span::raw(" Tab focus "),
        Span::raw(" 1/2 fullscreen "),
        Span::raw(" f fullscreen-focus "),
        Span::raw(" e exec "),
        Span::raw(" y copy-detail "),
        Span::raw(" q quit "),
        Span::raw(" ? help "),
    ])
    .gray();

    frame.render_widget(footer, area);
}

fn render_help(frame: &mut Frame) {
    let area = centered_rect(76, 82, frame.area());

    let help = Paragraph::new(vec![
        Line::styled(
            "Agy Replay TUI",
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Line::raw(""),
        Line::raw("Focus"),
        Line::raw("  Tab             switch focus between timeline/detail"),
        Line::raw(""),
        Line::raw("Timeline focus"),
        Line::raw("  j / Down        next event"),
        Line::raw("  k / Up          previous event"),
        Line::raw("  d / PageDown    move down half the timeline height"),
        Line::raw("  u / PageUp      move up half the timeline height"),
        Line::raw("  g / Home        first event"),
        Line::raw("  G / End         last event"),
        Line::raw(""),
        Line::raw("Detail focus"),
        Line::raw("  j / Down        scroll detail down one line"),
        Line::raw("  k / Up          scroll detail up one line"),
        Line::raw("  d / PageDown    scroll detail down half a page"),
        Line::raw("  u / PageUp      scroll detail up half a page"),
        Line::raw("  g / Home        scroll detail to top"),
        Line::raw("  G / End         scroll detail to bottom (last line visible)"),
        Line::raw("  n / N           next / previous search match"),
        Line::raw("  y               copy detail pane to clipboard"),
        Line::raw(""),
        Line::raw("View & Search"),
        Line::raw("  /               filter timeline while typing"),
        Line::raw("  1 / 2 / f       toggle timeline / detail / focused fullscreen"),
        Line::raw("  e               toggle run_command execution entries"),
        Line::raw("  ?               toggle help"),
        Line::raw("  Esc             leave fullscreen, clear filter, or quit"),
        Line::raw("  q / Ctrl-C      quit"),
    ])
    .block(Block::new().title(" Help ").borders(Borders::ALL))
    .wrap(Wrap { trim: false });

    frame.render_widget(Clear, area);
    frame.render_widget(help, area);
}

fn centered_rect(
    percent_x: u16,
    percent_y: u16,
    area: ratatui::layout::Rect,
) -> ratatui::layout::Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    const MAIN: &str = include_str!("../../tests/fixtures/main-session.jsonl");

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn loads_user_agent_and_parallel_run_commands_with_timestamps() {
        let entries = load_entries_from_str(MAIN).unwrap();
        let kinds: Vec<EntryKind> = entries.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            vec![
                EntryKind::User,
                EntryKind::User,
                EntryKind::Agent,
                EntryKind::Exec,
                EntryKind::Exec,
                EntryKind::Exec,
                EntryKind::Agent,
            ]
        );
        assert_eq!(entries[0].detail, "/plan");
        assert_eq!(entries[1].detail, "real user request");
        assert_eq!(entries[3].time.as_deref(), Some("2026-12-13 07:13"));
        assert!(entries[3].detail.contains("call_id: step-3"));
        assert!(entries[3].detail.contains("Script completed"));
        assert!(entries[4].detail.contains("call_id: step-4"));
        assert!(entries[4].detail.contains("git status"));
    }

    #[test]
    fn exec_toggle_and_search_filter_preserve_numbers_and_highlight_matches() {
        let entries = load_entries_from_str(MAIN).unwrap();
        let mut app = ReplayApp::new(entries, ExecVisibility::Hidden);
        assert_eq!(app.visible_indices.len(), 4);

        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.visible_indices.len(), 7);

        app.handle_key(key(KeyCode::Char('/')));
        for ch in "script".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.visible_indices.len(), 1);
        assert_eq!(app.display_numbers, vec![3]);

        // Render smoke check.
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();

        // Esc clears filter before quitting.
        assert_eq!(app.handle_key(key(KeyCode::Esc)), ReplayControl::Continue);
        assert!(app.query.is_empty());
        assert_eq!(app.handle_key(key(KeyCode::Esc)), ReplayControl::Quit);
    }
}
