use std::borrow::Cow;

use anyhow::{Result, bail};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordKind {
    UserInput,
    PlannerResponse,
    Generic,
    SystemMessage,
    Other,
}

#[derive(Deserialize)]
struct RecordHead<'a> {
    #[serde(rename = "type", borrow, default)]
    kind: Option<TypeField<'a>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TypeField<'a> {
    Name(#[serde(borrow)] Cow<'a, str>),
    Other(IgnoredAny),
}

// Reads only the root `type`; serde skips every other field without building values.
pub(crate) fn record_kind(line: &str) -> serde_json::Result<RecordKind> {
    let head: RecordHead = serde_json::from_str(line)?;
    let name = match &head.kind {
        Some(TypeField::Name(name)) => Some(name.as_ref()),
        Some(TypeField::Other(_)) | None => None,
    };
    Ok(match name {
        Some("USER_INPUT") => RecordKind::UserInput,
        Some("PLANNER_RESPONSE") => RecordKind::PlannerResponse,
        Some("GENERIC") => RecordKind::Generic,
        Some("SYSTEM_MESSAGE") => RecordKind::SystemMessage,
        _ => RecordKind::Other,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageRole {
    User,
    Agent,
}

impl MessageRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
    pub(crate) fn from_str(value: &str) -> Result<Self> {
        match value {
            "user" => Ok(Self::User),
            "agent" => Ok(Self::Agent),
            _ => bail!("invalid canonical message role {value}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedMessage {
    pub role: MessageRole,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FirstUserMessageConfidence {
    Unsourced,
    Confirmed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FirstUserMessageCandidate {
    pub confidence: FirstUserMessageConfidence,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolCallEntry {
    pub name: String,
    pub command_line: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GenericResult {
    pub step_index: Option<usize>,
    pub status: Option<String>,
    pub exit_code: Option<i64>,
    pub created_at_utc: Option<String>,
    pub completed_at_utc: Option<String>,
    pub output: String,
}

fn root_type(value: &Value) -> Option<&str> {
    value.get("type")?.as_str()
}

fn str_field<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field)?.as_str()
}

/// Extracts the human-typed prompt from an AGY `USER_INPUT` content payload.
/// AGY wraps prompts in `<USER_REQUEST>...</USER_REQUEST>` followed by
/// `<ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>` and optional `<USER_SETTINGS_CHANGE>`.
pub(crate) fn extract_user_request(raw: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";

    let mut parts = Vec::new();
    let mut found_tag = false;
    let mut rest = raw;
    while let Some(start) = rest.find(OPEN) {
        found_tag = true;
        let after_open = &rest[start + OPEN.len()..];
        let Some(end) = after_open.find(CLOSE) else {
            let trimmed = after_open.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
            return parts.join("\n\n");
        };
        let inner = after_open[..end].trim();
        if !inner.is_empty() {
            parts.push(inner);
        }
        rest = &after_open[end + CLOSE.len()..];
    }
    if found_tag {
        return parts.join("\n\n");
    }

    // Fallback for plain or unwrapped prompts (e.g. delegated subagent prompts).
    let cut = ["<ADDITIONAL_METADATA>", "<USER_SETTINGS_CHANGE>"]
        .into_iter()
        .filter_map(|tag| raw.find(tag))
        .min()
        .unwrap_or(raw.len());
    raw[..cut].trim().to_owned()
}

pub(crate) fn first_user_message_candidate(value: &Value) -> Option<FirstUserMessageCandidate> {
    if root_type(value)? != "USER_INPUT" {
        return None;
    }
    let raw = str_field(value, "content")?;
    let content = extract_user_request(raw);
    if content.trim().is_empty() {
        return None;
    }
    // Slash commands like `/plan` or `/model` are lower confidence than normal prompts.
    let confidence = if content.starts_with('/') {
        FirstUserMessageConfidence::Unsourced
    } else {
        FirstUserMessageConfidence::Confirmed
    };
    Some(FirstUserMessageCandidate {
        confidence,
        content,
    })
}

pub(crate) fn normalize_message_record(value: &Value) -> Option<NormalizedMessage> {
    match root_type(value)? {
        "USER_INPUT" => {
            let raw = str_field(value, "content")?;
            let content = extract_user_request(raw);
            (!content.trim().is_empty()).then_some(NormalizedMessage {
                role: MessageRole::User,
                content,
            })
        }
        "PLANNER_RESPONSE" => {
            let content = str_field(value, "content")?;
            (!content.trim().is_empty()).then(|| NormalizedMessage {
                role: MessageRole::Agent,
                content: content.to_owned(),
            })
        }
        _ => None,
    }
}

/// Returns all tool calls in a `PLANNER_RESPONSE` in positional order so subsequent
/// `GENERIC` records can be paired 1:1 with the calls that produced them.
pub(crate) fn planner_tool_calls(value: &Value) -> Vec<ToolCallEntry> {
    if root_type(value) != Some("PLANNER_RESPONSE") {
        return Vec::new();
    }
    let Some(calls) = value.get("tool_calls").and_then(Value::as_array) else {
        return Vec::new();
    };
    calls
        .iter()
        .filter_map(|call| {
            let name = str_field(call, "name")?.to_owned();
            let command_line = if name == "run_command" {
                call.pointer("/args/CommandLine")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            } else {
                None
            };
            Some(ToolCallEntry { name, command_line })
        })
        .collect()
}

pub(crate) fn parse_generic_result(value: &Value) -> Option<GenericResult> {
    if root_type(value)? != "GENERIC" {
        return None;
    }
    let step_index = value
        .get("step_index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok());
    let status = str_field(value, "status").map(ToOwned::to_owned);
    let exit_code = value.get("exit_code").and_then(Value::as_i64);
    let record_created = str_field(value, "created_at").and_then(rfc3339_to_utc);
    let raw_content = str_field(value, "content").unwrap_or_default();

    let (header_created, header_completed, output) = split_generic_headers(raw_content);
    let created_at_utc = header_created.or_else(|| record_created.clone());
    let completed_at_utc = header_completed.or_else(|| {
        if status.as_deref() == Some("RUNNING") {
            None
        } else {
            record_created
        }
    });

    Some(GenericResult {
        step_index,
        status,
        exit_code,
        created_at_utc,
        completed_at_utc,
        output,
    })
}

fn split_generic_headers(raw: &str) -> (Option<String>, Option<String>, String) {
    let mut created = None;
    let mut completed = None;
    let mut rest = raw;

    loop {
        let (line, tail) = match rest.split_once('\n') {
            Some((line, tail)) => (line.trim_end_matches('\r'), tail),
            None => (rest.trim_end_matches('\r'), ""),
        };
        if let Some(ts) = line.strip_prefix("Created At:")
            && created.is_none()
        {
            created = rfc3339_to_utc(ts.trim());
            rest = tail;
            continue;
        }
        if let Some(ts) = line.strip_prefix("Completed At:")
            && completed.is_none()
        {
            completed = rfc3339_to_utc(ts.trim());
            rest = tail;
            continue;
        }
        break;
    }

    (created, completed, rest.to_owned())
}

/// Converts an RFC 3339 timestamp (with `Z` or `±HH:MM`) into canonical UTC `YYYY-MM-DDTHH:MM:SS(.frac)?Z`.
pub(crate) fn rfc3339_to_utc(input: &str) -> Option<String> {
    let s = input.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut tail = &s[19..];
    let frac = if let Some(after_dot) = tail.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let frac = &tail[..1 + digits];
        tail = &after_dot[digits..];
        frac
    } else {
        ""
    };

    let offset_secs: i64 = if tail == "Z" || tail == "z" {
        return Some(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{frac}Z"
        ));
    } else if tail.len() == 6 && (tail.starts_with('+') || tail.starts_with('-')) {
        let sign: i64 = if tail.starts_with('+') { 1 } else { -1 };
        if tail.as_bytes()[3] != b':' {
            return None;
        }
        let off_h: i64 = tail[1..3].parse().ok()?;
        let off_m: i64 = tail[4..6].parse().ok()?;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (off_h * 3600 + off_m * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    let utc_days = total_secs.div_euclid(86_400);
    let rem = total_secs.rem_euclid(86_400);
    let (u_year, u_month, u_day) = civil_from_days(utc_days);
    let u_hour = rem / 3600;
    let u_min = (rem % 3600) / 60;
    let u_sec = rem % 60;
    Some(format!(
        "{u_year:04}-{u_month:02}-{u_day:02}T{u_hour:02}:{u_min:02}:{u_sec:02}{frac}Z"
    ))
}

// Howard Hinnant's civil date algorithms (days relative to 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn record_kind_reads_only_the_root_type() {
        assert_eq!(
            record_kind(r#"{"step_index":0,"type":"USER_INPUT","content":"hi"}"#).unwrap(),
            RecordKind::UserInput
        );
        assert_eq!(
            record_kind(r#"{"type":"PLANNER_RESPONSE"}"#).unwrap(),
            RecordKind::PlannerResponse
        );
        assert_eq!(
            record_kind(r#"{"type":"GENERIC"}"#).unwrap(),
            RecordKind::Generic
        );
        assert_eq!(
            record_kind(r#"{"type":"SYSTEM_MESSAGE"}"#).unwrap(),
            RecordKind::SystemMessage
        );
        assert_eq!(
            record_kind(r#"{"type":"UNKNOWN"}"#).unwrap(),
            RecordKind::Other
        );
        assert_eq!(record_kind(r#"{"type":1}"#).unwrap(), RecordKind::Other);
        assert_eq!(record_kind("{}").unwrap(), RecordKind::Other);
        assert!(record_kind("not-json").is_err());
    }

    #[test]
    fn extracts_user_request_blocks_and_strips_metadata() {
        let wrapped = "<USER_REQUEST>\nfix the parser\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-13\n</ADDITIONAL_METADATA>";
        assert_eq!(extract_user_request(wrapped), "fix the parser");

        let multi =
            "<USER_REQUEST>\nfirst\n</USER_REQUEST>\n<USER_REQUEST>\nsecond\n</USER_REQUEST>";
        assert_eq!(extract_user_request(multi), "first\n\nsecond");

        let plain = "plain delegated prompt\n<ADDITIONAL_METADATA>\nmeta\n</ADDITIONAL_METADATA>";
        assert_eq!(extract_user_request(plain), "plain delegated prompt");

        assert_eq!(
            extract_user_request("<USER_REQUEST>\n   \n</USER_REQUEST>"),
            ""
        );
    }

    #[test]
    fn normal_prompt_beats_slash_command_confidence() {
        let slash = json!({
            "type": "USER_INPUT",
            "content": "<USER_REQUEST>\n/plan\n</USER_REQUEST>\n<ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>"
        });
        let typed = json!({
            "type": "USER_INPUT",
            "content": "<USER_REQUEST>\nbuild the selector\n</USER_REQUEST>"
        });
        assert_eq!(
            first_user_message_candidate(&slash),
            Some(FirstUserMessageCandidate {
                confidence: FirstUserMessageConfidence::Unsourced,
                content: "/plan".to_owned(),
            })
        );
        assert_eq!(
            first_user_message_candidate(&typed),
            Some(FirstUserMessageCandidate {
                confidence: FirstUserMessageConfidence::Confirmed,
                content: "build the selector".to_owned(),
            })
        );
    }

    #[test]
    fn planner_content_is_agent_message_while_thinking_and_system_are_ignored() {
        let reply = json!({
            "type": "PLANNER_RESPONSE",
            "thinking": "internal chain of thought",
            "content": "Here is the answer."
        });
        assert_eq!(
            normalize_message_record(&reply),
            Some(NormalizedMessage {
                role: MessageRole::Agent,
                content: "Here is the answer.".to_owned(),
            })
        );

        let think_only = json!({
            "type": "PLANNER_RESPONSE",
            "thinking": "just thinking",
            "tool_calls": [{"name": "read_file", "args": {"Path": "/tmp/a"}}]
        });
        assert_eq!(normalize_message_record(&think_only), None);

        let sys = json!({
            "type": "SYSTEM_MESSAGE",
            "source": "SYSTEM",
            "content": "<SYSTEM_MESSAGE>background finished</SYSTEM_MESSAGE>"
        });
        assert_eq!(normalize_message_record(&sys), None);
    }

    #[test]
    fn planner_tool_calls_preserves_order_and_extracts_run_command() {
        let record = json!({
            "type": "PLANNER_RESPONSE",
            "tool_calls": [
                {"name": "read_file", "args": {"Path": "/tmp/a"}},
                {"name": "run_command", "args": {"CommandLine": "git status"}},
                {"name": "run_command", "args": {"CommandLine": "cargo test"}}
            ]
        });
        assert_eq!(
            planner_tool_calls(&record),
            vec![
                ToolCallEntry {
                    name: "read_file".to_owned(),
                    command_line: None,
                },
                ToolCallEntry {
                    name: "run_command".to_owned(),
                    command_line: Some("git status".to_owned()),
                },
                ToolCallEntry {
                    name: "run_command".to_owned(),
                    command_line: Some("cargo test".to_owned()),
                },
            ]
        );
    }

    #[test]
    fn generic_result_parses_timestamps_and_strips_header_lines() {
        let done = json!({
            "step_index": 4,
            "type": "GENERIC",
            "status": "DONE",
            "exit_code": 0,
            "created_at": "2026-12-13T07:13:17Z",
            "content": "Created At: 2026-12-13T16:13:17+09:00\nCompleted At: 2026-12-13T16:13:19+09:00\nCommand exited with code 0.\n\nCommand output:\nclean\n"
        });
        assert_eq!(
            parse_generic_result(&done),
            Some(GenericResult {
                step_index: Some(4),
                status: Some("DONE".to_owned()),
                exit_code: Some(0),
                created_at_utc: Some("2026-12-13T07:13:17Z".to_owned()),
                completed_at_utc: Some("2026-12-13T07:13:19Z".to_owned()),
                output: "Command exited with code 0.\n\nCommand output:\nclean\n".to_owned(),
            })
        );

        let running = json!({
            "step_index": 134,
            "type": "GENERIC",
            "status": "RUNNING",
            "created_at": "2026-12-13T07:22:00Z",
            "content": "Created At: 2026-12-13T16:22:00+09:00\nTool is running as a background task"
        });
        let parsed = parse_generic_result(&running).unwrap();
        assert_eq!(
            parsed.created_at_utc.as_deref(),
            Some("2026-12-13T07:22:00Z")
        );
        assert_eq!(parsed.completed_at_utc, None);
        assert_eq!(parsed.output, "Tool is running as a background task");
    }

    #[test]
    fn rfc3339_offset_converts_across_date_boundary() {
        assert_eq!(
            rfc3339_to_utc("2026-01-01T01:30:00+09:00").as_deref(),
            Some("2025-12-31T16:30:00Z")
        );
        assert_eq!(
            rfc3339_to_utc("2026-12-31T23:30:00-02:00").as_deref(),
            Some("2027-01-01T01:30:00Z")
        );
        assert_eq!(
            rfc3339_to_utc("2026-12-13T07:13:17.250Z").as_deref(),
            Some("2026-12-13T07:13:17.250Z")
        );
    }
}
