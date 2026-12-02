use chrono::{DateTime, FixedOffset};
use memchr::memchr_iter;
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};

use crate::gateway::Provider;
use crate::parse::parse_timestamp;
use crate::value::{field, field_bool, field_str, normalize_last_wins};

fn field_i64(value: &Value, key: &str) -> Option<i64> {
    field(value, key).and_then(JsonValueTrait::as_i64)
}

const CURSOR_IDE_ROLES: &[&str] = &["user", "assistant", "system", "tool", "developer"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorFormat {
    IdeJsonl,
    StreamJson,
    CloudJson,
    CloudConversationV0,
    CloudSseV1,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CursorUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
}

#[derive(Debug, Clone)]
pub enum CursorBlock {
    Text(String),
    Thinking(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
        raw: Option<Value>,
    },
}

#[derive(Debug, Clone)]
pub enum CursorEventKind {
    User {
        text: String,
        blocks: Vec<CursorBlock>,
        is_meta: bool,
    },
    Assistant {
        blocks: Vec<CursorBlock>,
        stop_reason: Option<String>,
        usage: Option<CursorUsage>,
    },
    ToolCall {
        call_id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        call_id: String,
        content: String,
        is_error: bool,
        raw: Option<Value>,
    },
    Thinking {
        text: String,
    },
    Status {
        status: String,
        terminal: bool,
        raw: Value,
    },
    Other {
        ty: String,
        raw: Value,
    },
}

#[derive(Debug, Clone)]
pub struct CursorEvent {
    pub line_index: usize,
    pub id: Option<String>,
    pub timestamp: Option<DateTime<FixedOffset>>,
    pub model: Option<String>,
    pub kind: CursorEventKind,
}

#[derive(Debug, Clone)]
pub struct CursorSession {
    pub provider: Provider,
    pub format: CursorFormat,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub version: Option<String>,
    pub is_subagent: bool,
    pub fallback_timestamp: Option<DateTime<FixedOffset>>,
    pub events: Vec<CursorEvent>,
}

/// Sniff whether `bytes` is a Cursor IDE / `cursor-agent` or Cursor Cloud Agent transcript.
/// Returns `None` for Claude Code, Codex, or unrecognized payloads.
pub fn sniff_cursor_provider(bytes: &[u8]) -> Option<Provider> {
    let trimmed = trim_ascii_start(bytes);
    if trimmed.is_empty() {
        return None;
    }

    // 1. REST v1 SSE stream (`event: ...` / `data: ...`)
    if looks_like_sse(trimmed) {
        return Some(Provider::CursorCloud);
    }

    // 2. Top-level JSON array (Cloud Agent `transcript.json` array form)
    if trimmed[0] == b'[' {
        if let Ok(val) = sonic_rs::from_slice::<Value>(trimmed) {
            if val.is_array() {
                return Some(Provider::CursorCloud);
            }
        }
    }

    // 3. Inspect first non-blank line
    let line = first_non_blank_line(trimmed)?;
    if let Ok(mut value) = sonic_rs::from_slice::<Value>(line) {
        normalize_last_wins(&mut value);
        if value.is_object() {
            if let Some(provider) = classify_json_object(&value) {
                return Some(provider);
            }
        }
        return None;
    }

    // 4. Multi-line pretty-printed JSON document (Cloud Agent `transcript.json` or v0 conversation)
    if trimmed[0] == b'{' {
        if let Ok(mut value) = sonic_rs::from_slice::<Value>(trimmed) {
            normalize_last_wins(&mut value);
            if let Some(provider) = classify_whole_json_document(&value) {
                return Some(provider);
            }
        }
    }

    None
}

fn classify_json_object(value: &Value) -> Option<Provider> {
    let ty = field_str(value, "type");
    let role = field_str(value, "role");

    // Single-line Cloud Agent conversation / transcript object (v0 or batch-fetch-details)
    if ty.is_none() && role.is_none() {
        if let Some(provider) = classify_whole_json_document(value) {
            return Some(provider);
        }
    }

    // Cursor IDE JSONL: top-level `role` without Claude's `type`
    if ty.is_none() && role.is_some_and(|r| CURSOR_IDE_ROLES.contains(&r)) {
        return Some(Provider::CursorIde);
    }

    // Cursor IDE explicit envelope markers without CC's mandatory `sessionId`
    if field_str(value, "sessionId").is_none()
        && (field_str(value, "conversation_id").is_some()
            || field_str(value, "bubbleId").is_some()
            || field_str(value, "cursor_version").is_some())
    {
        return Some(Provider::CursorIde);
    }

    // `cursor-agent --output-format stream-json` shapes:
    // - `{"type": "tool_call", "subtype": "started"|"completed", "tool_call": {...}}`
    // - `{"type": "system", "subtype": "init", "session_id": "...", ...}` (snake_case session_id, no uuid/sessionId)
    // - `{"type": "thinking", "subtype": "delta"|"completed", ...}`
    // - `{"type": "user"|"assistant", "message": {...}, "session_id": "..."}` (snake_case session_id, no uuid/sessionId)
    // - `{"type": "result", "subtype": "success"|"error", "session_id": "..."}`
    if field_str(value, "uuid").is_none() && field_str(value, "sessionId").is_none() {
        match ty {
            Some("tool_call") if field(value, "tool_call").is_some() => {
                return Some(Provider::CursorIde);
            }
            Some("thinking")
                if field_str(value, "subtype").is_some()
                    || field_str(value, "session_id").is_some() =>
            {
                return Some(Provider::CursorIde);
            }
            Some("system")
                if field_str(value, "subtype") == Some("init")
                    && field_str(value, "session_id").is_some() =>
            {
                return Some(Provider::CursorIde);
            }
            Some("result")
                if field_str(value, "session_id").is_some()
                    && field_str(value, "subtype").is_some() =>
            {
                return Some(Provider::CursorIde);
            }
            Some("user" | "assistant") if field_str(value, "session_id").is_some() => {
                return Some(Provider::CursorIde);
            }
            _ => {}
        }
    }

    // Cloud Agent v0 message item if emitted as NDJSON (`user_message` / `assistant_message`)
    if matches!(ty, Some("user_message" | "assistant_message")) {
        return Some(Provider::CursorCloud);
    }

    None
}

fn classify_whole_json_document(value: &Value) -> Option<Provider> {
    if !value.is_object() {
        return None;
    }
    let has_cloud_id = field_str(value, "bcId").is_some()
        || field_str(value, "agentId").is_some()
        || field_str(value, "cloudAgentId").is_some()
        || field_str(value, "id").is_some_and(|id| id.starts_with("bc-"));
    let has_messages = field(value, "messages").is_some_and(JsonValueTrait::is_array);
    let has_turns = field(value, "turns").is_some_and(JsonValueTrait::is_array);
    let has_events = field(value, "events").is_some_and(JsonValueTrait::is_array);
    let has_conversation = field(value, "conversation").is_some_and(JsonValueTrait::is_array);

    if has_cloud_id && (has_messages || has_turns || has_events || has_conversation) {
        return Some(Provider::CursorCloud);
    }
    if has_messages {
        if let Some(arr) = field(value, "messages").and_then(Value::as_array) {
            if arr.iter().any(|item| {
                matches!(
                    field_str(item, "type"),
                    Some("user_message" | "assistant_message")
                ) || field_str(item, "role").is_some()
            }) || arr.is_empty()
            {
                return Some(Provider::CursorCloud);
            }
        }
    }
    if has_turns || has_conversation {
        return Some(Provider::CursorCloud);
    }
    if has_events && field_str(value, "type").is_none() {
        return Some(Provider::CursorCloud);
    }
    None
}

fn looks_like_sse(trimmed: &[u8]) -> bool {
    let Some(first) = first_non_blank_line(trimmed) else {
        return false;
    };
    let line = trim_ascii_start(first);
    if !(line.starts_with(b"event:") || line.starts_with(b"data:")) {
        return false;
    }
    // Confirm there is a `data:` line somewhere in the payload
    for raw_line in trimmed.split(|&b| b == b'\n') {
        let l = trim_ascii_start(raw_line);
        if l.starts_with(b"data:") {
            return true;
        }
    }
    false
}

pub fn parse_cursor_bytes(bytes: &[u8]) -> CursorSession {
    parse_cursor_impl(bytes, None, None)
}

pub fn parse_cursor_remote(
    bc_id: &str,
    body: &[u8],
    fetched_at: Option<DateTime<FixedOffset>>,
) -> CursorSession {
    let mut session = parse_cursor_impl(body, Some(bc_id), fetched_at);
    session.provider = Provider::CursorCloud;
    if session.session_id.is_none() {
        session.session_id = Some(bc_id.to_string());
    }
    session.fallback_timestamp = fetched_at;
    session
}

fn parse_cursor_impl(
    bytes: &[u8],
    default_session_id: Option<&str>,
    fallback_timestamp: Option<DateTime<FixedOffset>>,
) -> CursorSession {
    let trimmed = trim_ascii_start(bytes);
    if looks_like_sse(trimmed) {
        return parse_cloud_sse(trimmed, default_session_id, fallback_timestamp);
    }
    if trimmed.starts_with(b"[") {
        if let Ok(mut value) = sonic_rs::from_slice::<Value>(trimmed) {
            normalize_last_wins(&mut value);
            if value.is_array() {
                return parse_cloud_array(&value, default_session_id, fallback_timestamp);
            }
        }
    }
    if trimmed.starts_with(b"{") {
        // Check if this is a single JSON document (pretty-printed or single-line Cloud JSON)
        if let Ok(mut value) = sonic_rs::from_slice::<Value>(trimmed) {
            normalize_last_wins(&mut value);
            if classify_whole_json_document(&value).is_some() {
                return parse_cloud_document(&value, default_session_id, fallback_timestamp);
            }
        }
    }
    parse_ndjson(bytes, default_session_id, fallback_timestamp)
}

fn parse_ndjson(
    bytes: &[u8],
    default_session_id: Option<&str>,
    fallback_timestamp: Option<DateTime<FixedOffset>>,
) -> CursorSession {
    let mut session = CursorSession {
        provider: Provider::CursorIde,
        format: CursorFormat::IdeJsonl,
        session_id: default_session_id.map(str::to_string),
        cwd: None,
        model: None,
        version: None,
        is_subagent: false,
        fallback_timestamp,
        events: Vec::new(),
    };

    let mut start = 0usize;
    let mut line_index = 0usize;
    let mut saw_stream_json = false;
    let mut saw_cloud_msg = false;

    for pos in memchr_iter(b'\n', bytes) {
        process_ndjson_line(
            &bytes[start..pos],
            line_index,
            &mut session,
            &mut saw_stream_json,
            &mut saw_cloud_msg,
        );
        start = pos + 1;
        line_index += 1;
    }
    if start < bytes.len() {
        process_ndjson_line(
            &bytes[start..],
            line_index,
            &mut session,
            &mut saw_stream_json,
            &mut saw_cloud_msg,
        );
    }

    if saw_stream_json {
        session.format = CursorFormat::StreamJson;
    } else if saw_cloud_msg {
        session.provider = Provider::CursorCloud;
        session.format = CursorFormat::CloudConversationV0;
    }

    session
}

fn process_ndjson_line(
    raw_line: &[u8],
    line_index: usize,
    session: &mut CursorSession,
    saw_stream_json: &mut bool,
    saw_cloud_msg: &mut bool,
) {
    if raw_line.iter().all(u8::is_ascii_whitespace) {
        return;
    }
    let Ok(mut value) = sonic_rs::from_slice::<Value>(raw_line) else {
        return;
    };
    normalize_last_wins(&mut value);
    if !value.is_object() {
        return;
    }

    extract_session_meta(&value, session);

    if matches!(
        field_str(&value, "type"),
        Some("tool_call" | "thinking" | "result")
    ) || (field_str(&value, "type") == Some("system")
        && field_str(&value, "subtype") == Some("init"))
    {
        *saw_stream_json = true;
    }
    if matches!(
        field_str(&value, "type"),
        Some("user_message" | "assistant_message")
    ) {
        *saw_cloud_msg = true;
    }

    if let Some(event) = parse_json_item(&value, line_index) {
        session.events.push(event);
    }
}

fn parse_cloud_document(
    doc: &Value,
    default_session_id: Option<&str>,
    fallback_timestamp: Option<DateTime<FixedOffset>>,
) -> CursorSession {
    let session_id = field_str(doc, "bcId")
        .or_else(|| field_str(doc, "agentId"))
        .or_else(|| field_str(doc, "cloudAgentId"))
        .or_else(|| field_str(doc, "session_id"))
        .or_else(|| field_str(doc, "conversation_id"))
        .or_else(|| field_str(doc, "id"))
        .map(str::to_string)
        .or_else(|| default_session_id.map(str::to_string));

    let is_v0 = field(doc, "messages")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|item| {
                matches!(
                    field_str(item, "type"),
                    Some("user_message" | "assistant_message")
                )
            })
        });

    let mut session = CursorSession {
        provider: Provider::CursorCloud,
        format: if is_v0 {
            CursorFormat::CloudConversationV0
        } else {
            CursorFormat::CloudJson
        },
        session_id,
        cwd: field_str(doc, "cwd")
            .or_else(|| field_str(doc, "workspacePath"))
            .map(str::to_string),
        model: field_str(doc, "model").map(str::to_string),
        version: field_str(doc, "cursor_version")
            .or_else(|| field_str(doc, "version"))
            .map(str::to_string),
        is_subagent: field_bool(doc, "isSubagent"),
        fallback_timestamp: extract_timestamp(doc).or(fallback_timestamp),
        events: Vec::new(),
    };

    let items = field(doc, "messages")
        .or_else(|| field(doc, "turns"))
        .or_else(|| field(doc, "events"))
        .or_else(|| field(doc, "conversation"))
        .and_then(Value::as_array);

    if let Some(arr) = items {
        for (idx, item) in arr.iter().enumerate() {
            extract_session_meta(item, &mut session);
            if let Some(event) = parse_json_item(item, idx) {
                session.events.push(event);
            }
        }
    }

    session
}

fn parse_cloud_array(
    arr_val: &Value,
    default_session_id: Option<&str>,
    fallback_timestamp: Option<DateTime<FixedOffset>>,
) -> CursorSession {
    let mut session = CursorSession {
        provider: Provider::CursorCloud,
        format: CursorFormat::CloudJson,
        session_id: default_session_id.map(str::to_string),
        cwd: None,
        model: None,
        version: None,
        is_subagent: false,
        fallback_timestamp,
        events: Vec::new(),
    };
    if let Some(arr) = arr_val.as_array() {
        for (idx, item) in arr.iter().enumerate() {
            extract_session_meta(item, &mut session);
            if let Some(event) = parse_json_item(item, idx) {
                session.events.push(event);
            }
        }
    }
    session
}

fn parse_cloud_sse(
    bytes: &[u8],
    default_session_id: Option<&str>,
    fallback_timestamp: Option<DateTime<FixedOffset>>,
) -> CursorSession {
    let mut session = CursorSession {
        provider: Provider::CursorCloud,
        format: CursorFormat::CloudSseV1,
        session_id: default_session_id.map(str::to_string),
        cwd: None,
        model: None,
        version: None,
        is_subagent: false,
        fallback_timestamp,
        events: Vec::new(),
    };

    let text = String::from_utf8_lossy(bytes);
    let mut current_event: Option<String> = None;
    let mut current_id: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();
    let mut frame_index = 0usize;

    let flush = |event_name: &mut Option<String>,
                 event_id: &mut Option<String>,
                 data: &mut Vec<String>,
                 idx: &mut usize,
                 session: &mut CursorSession| {
        if data.is_empty() && event_name.is_none() {
            return;
        }
        let payload_str = data.join("\n");
        let ev_name = event_name.take();
        let ev_id = event_id.take();
        data.clear();
        if payload_str.trim().is_empty() || payload_str.trim() == "[DONE]" {
            if let Some(name) = ev_name {
                if name == "done" {
                    session.events.push(CursorEvent {
                        line_index: *idx,
                        id: ev_id,
                        timestamp: None,
                        model: None,
                        kind: CursorEventKind::Status {
                            status: "done".to_string(),
                            terminal: true,
                            raw: Value::from("done"),
                        },
                    });
                    *idx += 1;
                }
            }
            return;
        }

        if let Ok(mut val) = sonic_rs::from_str::<Value>(&payload_str) {
            normalize_last_wins(&mut val);
            extract_session_meta(&val, session);
            if let Some(mut event) = parse_sse_frame(ev_name.as_deref(), &val, *idx) {
                if event.id.is_none() {
                    event.id = ev_id;
                }
                session.events.push(event);
                *idx += 1;
            }
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            flush(
                &mut current_event,
                &mut current_id,
                &mut data_lines,
                &mut frame_index,
                &mut session,
            );
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            current_event = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("id:") {
            current_id = Some(rest.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            let trimmed = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(trimmed.to_string());
        }
    }
    flush(
        &mut current_event,
        &mut current_id,
        &mut data_lines,
        &mut frame_index,
        &mut session,
    );

    session
}

fn parse_sse_frame(event_name: Option<&str>, value: &Value, index: usize) -> Option<CursorEvent> {
    let ts = extract_timestamp(value);
    let model = field_str(value, "model").map(str::to_string);
    let id = extract_event_id(value);
    let effective_type = event_name.or_else(|| field_str(value, "type"));

    match effective_type {
        Some("user" | "user_message") => parse_user_item(value, index, id, ts, model),
        Some("assistant" | "assistant_message") => {
            parse_assistant_item(value, index, id, ts, model)
        }
        Some("thinking") => {
            let text = field_str(value, "text")
                .or_else(|| field_str(value, "thinking"))
                .or_else(|| field_str(value, "content"))
                .unwrap_or_default()
                .to_string();
            if text.is_empty() {
                return None;
            }
            Some(CursorEvent {
                line_index: index,
                id,
                timestamp: ts,
                model,
                kind: CursorEventKind::Thinking { text },
            })
        }
        Some("tool_call") => parse_tool_call_item(value, index, id, ts, model),
        Some("tool_result") => parse_tool_result_item(value, index, id, ts, model),
        Some("status") => {
            let status = field_str(value, "status")
                .or_else(|| field_str(value, "state"))
                .unwrap_or("status")
                .to_string();
            let terminal = matches!(
                status.to_ascii_lowercase().as_str(),
                "finished" | "completed" | "done" | "error" | "failed" | "stopped" | "cancelled"
            );
            Some(CursorEvent {
                line_index: index,
                id,
                timestamp: ts,
                model,
                kind: CursorEventKind::Status {
                    status,
                    terminal,
                    raw: value.clone(),
                },
            })
        }
        Some("result" | "done") => Some(CursorEvent {
            line_index: index,
            id,
            timestamp: ts,
            model,
            kind: CursorEventKind::Status {
                status: field_str(value, "subtype")
                    .or_else(|| field_str(value, "status"))
                    .unwrap_or("done")
                    .to_string(),
                terminal: true,
                raw: value.clone(),
            },
        }),
        _ => parse_json_item(value, index),
    }
}

fn parse_json_item(value: &Value, line_index: usize) -> Option<CursorEvent> {
    if !value.is_object() {
        return None;
    }
    let ts = extract_timestamp(value);
    let model = field_str(value, "model")
        .or_else(|| field(value, "message").and_then(|m| field_str(m, "model")))
        .map(str::to_string);
    let id = extract_event_id(value);
    let ty = field_str(value, "type");
    let role = field_str(value, "role")
        .or_else(|| field(value, "message").and_then(|m| field_str(m, "role")));

    match ty {
        Some("user" | "user_message") => parse_user_item(value, line_index, id, ts, model),
        Some("assistant" | "assistant_message") => {
            parse_assistant_item(value, line_index, id, ts, model)
        }
        Some("tool_call") => parse_tool_call_item(value, line_index, id, ts, model),
        Some("tool_result") => parse_tool_result_item(value, line_index, id, ts, model),
        Some("thinking") => {
            let text = field_str(value, "text")
                .or_else(|| field_str(value, "thinking"))
                .unwrap_or_default()
                .to_string();
            if text.is_empty() {
                return None;
            }
            Some(CursorEvent {
                line_index,
                id,
                timestamp: ts,
                model,
                kind: CursorEventKind::Thinking { text },
            })
        }
        Some("system") => Some(CursorEvent {
            line_index,
            id,
            timestamp: ts,
            model,
            kind: CursorEventKind::Status {
                status: field_str(value, "subtype").unwrap_or("system").to_string(),
                terminal: false,
                raw: value.clone(),
            },
        }),
        Some("result") => Some(CursorEvent {
            line_index,
            id,
            timestamp: ts,
            model,
            kind: CursorEventKind::Status {
                status: field_str(value, "subtype").unwrap_or("result").to_string(),
                terminal: true,
                raw: value.clone(),
            },
        }),
        Some(other) => Some(CursorEvent {
            line_index,
            id,
            timestamp: ts,
            model,
            kind: CursorEventKind::Other {
                ty: other.to_string(),
                raw: value.clone(),
            },
        }),
        None => match role {
            Some("user") => parse_user_item(value, line_index, id, ts, model),
            Some("developer" | "system") => {
                let mut ev = parse_user_item(value, line_index, id, ts, model)?;
                if let CursorEventKind::User { is_meta, .. } = &mut ev.kind {
                    *is_meta = true;
                }
                Some(ev)
            }
            Some("assistant") => parse_assistant_item(value, line_index, id, ts, model),
            Some("tool") => parse_tool_result_item(value, line_index, id, ts, model),
            _ => Some(CursorEvent {
                line_index,
                id,
                timestamp: ts,
                model,
                kind: CursorEventKind::Other {
                    ty: "cursor_other".to_string(),
                    raw: value.clone(),
                },
            }),
        },
    }
}

fn parse_user_item(
    value: &Value,
    line_index: usize,
    id: Option<String>,
    timestamp: Option<DateTime<FixedOffset>>,
    model: Option<String>,
) -> Option<CursorEvent> {
    let is_meta = field_bool(value, "isMeta") || field_bool(value, "is_meta");
    let content_node = field(value, "message")
        .and_then(|m| field(m, "content"))
        .or_else(|| field(value, "content"))
        .or_else(|| field(value, "text"));

    let mut blocks = Vec::new();
    let mut text_parts = Vec::new();

    if let Some(node) = content_node {
        if let Some(s) = node.as_str() {
            text_parts.push(s.to_string());
        } else if let Some(arr) = node.as_array() {
            for item in arr.iter() {
                if let Some(block) = parse_content_block(item, line_index) {
                    if let CursorBlock::Text(ref t) = block {
                        text_parts.push(t.clone());
                    }
                    blocks.push(block);
                }
            }
        }
    }

    Some(CursorEvent {
        line_index,
        id,
        timestamp,
        model,
        kind: CursorEventKind::User {
            text: text_parts.join(" "),
            blocks,
            is_meta,
        },
    })
}

fn parse_assistant_item(
    value: &Value,
    line_index: usize,
    id: Option<String>,
    timestamp: Option<DateTime<FixedOffset>>,
    model: Option<String>,
) -> Option<CursorEvent> {
    let message = field(value, "message");
    let content_node = message
        .and_then(|m| field(m, "content"))
        .or_else(|| field(value, "content"))
        .or_else(|| field(value, "text"));

    let mut blocks = Vec::new();

    if let Some(thinking) = field_str(value, "thinking") {
        if !thinking.is_empty() {
            blocks.push(CursorBlock::Thinking(thinking.to_string()));
        }
    }

    if let Some(node) = content_node {
        if let Some(s) = node.as_str() {
            if !s.is_empty() {
                blocks.push(CursorBlock::Text(s.to_string()));
            }
        } else if let Some(arr) = node.as_array() {
            for (b_idx, item) in arr.iter().enumerate() {
                if let Some(block) = parse_content_block(item, line_index * 1000 + b_idx) {
                    blocks.push(block);
                }
            }
        }
    }

    // Handle inline `tool_calls` array (OpenAI / Cloud Agent shape)
    if let Some(tool_calls) = field(value, "tool_calls")
        .or_else(|| message.and_then(|m| field(m, "tool_calls")))
        .and_then(Value::as_array)
    {
        for (idx, tc) in tool_calls.iter().enumerate() {
            if let Some(block) = parse_openai_tool_call(tc, line_index, idx) {
                blocks.push(block);
            }
        }
    }

    let stop_reason = field_str(value, "stop_reason")
        .or_else(|| message.and_then(|m| field_str(m, "stop_reason")))
        .map(str::to_string);
    let usage =
        extract_usage(field(value, "usage").or_else(|| message.and_then(|m| field(m, "usage"))));

    Some(CursorEvent {
        line_index,
        id,
        timestamp,
        model,
        kind: CursorEventKind::Assistant {
            blocks,
            stop_reason,
            usage,
        },
    })
}

fn parse_content_block(item: &Value, seq: usize) -> Option<CursorBlock> {
    let ty = field_str(item, "type");
    match ty {
        Some("text" | "output_text" | "input_text") => {
            let text = field_str(item, "text")
                .or_else(|| field_str(item, "content"))
                .unwrap_or_default()
                .to_string();
            Some(CursorBlock::Text(text))
        }
        Some("thinking" | "reasoning") => {
            let text = field_str(item, "thinking")
                .or_else(|| field_str(item, "text"))
                .or_else(|| field_str(item, "summary"))
                .unwrap_or_default()
                .to_string();
            Some(CursorBlock::Thinking(text))
        }
        Some("tool_use" | "tool_call") => {
            let id = field_str(item, "id")
                .or_else(|| field_str(item, "call_id"))
                .map(str::to_string)
                .unwrap_or_else(|| format!("cursor-call-{seq}"));
            let name = field_str(item, "name")
                .or_else(|| field_str(item, "tool"))
                .unwrap_or("unknown")
                .to_string();
            let input = field(item, "input")
                .or_else(|| field(item, "arguments"))
                .or_else(|| field(item, "args"))
                .map(decode_json_or_clone)
                .unwrap_or_else(|| sonic_rs::json!({}));
            Some(CursorBlock::ToolUse { id, name, input })
        }
        Some("tool_result") => {
            let tool_use_id = field_str(item, "tool_use_id")
                .or_else(|| field_str(item, "call_id"))
                .or_else(|| field_str(item, "id"))
                .unwrap_or_default()
                .to_string();
            let content =
                extract_result_text(field(item, "content").or_else(|| field(item, "output")));
            let is_error = field_bool(item, "is_error") || field_bool(item, "isError");
            let raw = field(item, "toolUseResult")
                .or_else(|| field(item, "result"))
                .cloned();
            Some(CursorBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                raw,
            })
        }
        _ => field_str(item, "text").map(|t| CursorBlock::Text(t.to_string())),
    }
}

fn parse_openai_tool_call(tc: &Value, line_index: usize, idx: usize) -> Option<CursorBlock> {
    let id = field_str(tc, "id")
        .or_else(|| field_str(tc, "call_id"))
        .map(str::to_string)
        .unwrap_or_else(|| format!("cursor-call-{line_index}-{idx}"));
    if let Some(func) = field(tc, "function") {
        let name = field_str(func, "name").unwrap_or("unknown").to_string();
        let input = field(func, "arguments")
            .map(decode_json_or_clone)
            .unwrap_or_else(|| sonic_rs::json!({}));
        return Some(CursorBlock::ToolUse { id, name, input });
    }
    let name = field_str(tc, "name")
        .or_else(|| field_str(tc, "tool"))?
        .to_string();
    let input = field(tc, "input")
        .or_else(|| field(tc, "args"))
        .or_else(|| field(tc, "arguments"))
        .map(decode_json_or_clone)
        .unwrap_or_else(|| sonic_rs::json!({}));
    Some(CursorBlock::ToolUse { id, name, input })
}

fn parse_tool_call_item(
    value: &Value,
    line_index: usize,
    id: Option<String>,
    timestamp: Option<DateTime<FixedOffset>>,
    model: Option<String>,
) -> Option<CursorEvent> {
    let call_id = field_str(value, "call_id")
        .or_else(|| field_str(value, "tool_call_id"))
        .or_else(|| field_str(value, "id"))
        .map(str::to_string)
        .unwrap_or_else(|| format!("cursor-call-{line_index}"));
    let subtype = field_str(value, "subtype");

    // `cursor-agent` `stream-json` envelope: `{"type": "tool_call", "subtype": "started"|"completed", "tool_call": {"shellToolCall": {"args": {...}, "result": {...}}}}`
    if let Some(tc_obj) = field(value, "tool_call").and_then(Value::as_object) {
        if let Some((wrapper_key, inner)) = tc_obj.iter().next() {
            if subtype == Some("completed") || field(inner, "result").is_some() {
                let result_val = field(inner, "result").unwrap_or(inner);
                let is_error = field(result_val, "error").is_some()
                    || field(result_val, "rejected").is_some()
                    || field_bool(result_val, "is_error");
                let content = extract_stream_tool_result_text(result_val);
                return Some(CursorEvent {
                    line_index,
                    id,
                    timestamp,
                    model,
                    kind: CursorEventKind::ToolResult {
                        call_id,
                        content,
                        is_error,
                        raw: Some(result_val.clone()),
                    },
                });
            }
            let name = normalize_stream_tool_name(wrapper_key, inner);
            let input = field(inner, "args")
                .or_else(|| field(inner, "input"))
                .map(decode_json_or_clone)
                .unwrap_or_else(|| sonic_rs::json!({}));
            return Some(CursorEvent {
                line_index,
                id,
                timestamp,
                model,
                kind: CursorEventKind::ToolCall {
                    call_id,
                    name,
                    input,
                },
            });
        }
    }

    // Flat SSE / Cloud tool_call shape: `{"name": "Shell", "call_id": "...", "input": {...}}`
    let name = field_str(value, "name")
        .or_else(|| field_str(value, "tool"))
        .unwrap_or("unknown")
        .to_string();
    let input = field(value, "input")
        .or_else(|| field(value, "args"))
        .or_else(|| field(value, "arguments"))
        .map(decode_json_or_clone)
        .unwrap_or_else(|| sonic_rs::json!({}));
    Some(CursorEvent {
        line_index,
        id,
        timestamp,
        model,
        kind: CursorEventKind::ToolCall {
            call_id,
            name,
            input,
        },
    })
}

fn parse_tool_result_item(
    value: &Value,
    line_index: usize,
    id: Option<String>,
    timestamp: Option<DateTime<FixedOffset>>,
    model: Option<String>,
) -> Option<CursorEvent> {
    let call_id = field_str(value, "tool_use_id")
        .or_else(|| field_str(value, "tool_call_id"))
        .or_else(|| field_str(value, "call_id"))
        .or_else(|| field_str(value, "id"))
        .unwrap_or_default()
        .to_string();
    let content = extract_result_text(
        field(value, "content")
            .or_else(|| field(value, "output"))
            .or_else(|| field(value, "result")),
    );
    let is_error = field_bool(value, "is_error")
        || field_bool(value, "isError")
        || field(value, "error").is_some_and(|e| !e.is_null());
    Some(CursorEvent {
        line_index,
        id,
        timestamp,
        model,
        kind: CursorEventKind::ToolResult {
            call_id,
            content,
            is_error,
            raw: field(value, "result").cloned(),
        },
    })
}

fn normalize_stream_tool_name(wrapper_key: &str, inner: &Value) -> String {
    match wrapper_key {
        "shellToolCall" | "runTerminalCommandToolCall" => "Shell".to_string(),
        "editToolCall" | "strReplaceToolCall" | "editFileToolCall" => "StrReplace".to_string(),
        "writeToolCall" | "writeFileToolCall" => "Write".to_string(),
        "readToolCall" | "readFileToolCall" => "Read".to_string(),
        "deleteToolCall" | "deleteFileToolCall" => "Delete".to_string(),
        "grepToolCall" | "ripgrepToolCall" => "Grep".to_string(),
        "globToolCall" | "globFileSearchToolCall" => "Glob".to_string(),
        "askQuestionToolCall" => "AskQuestion".to_string(),
        "writeCanvasToolCall" => "WriteCanvas".to_string(),
        "readCanvasToolCall" => "ReadCanvas".to_string(),
        "mcpToolCall" => {
            let server = field_str(inner, "serverName")
                .or_else(|| field_str(inner, "server"))
                .or_else(|| field(inner, "args").and_then(|a| field_str(a, "server")));
            let tool = field_str(inner, "toolName")
                .or_else(|| field_str(inner, "name"))
                .or_else(|| field(inner, "args").and_then(|a| field_str(a, "name")));
            match (server, tool) {
                (Some(s), Some(t)) => format!("mcp__{s}__{t}"),
                (None, Some(t)) => t.to_string(),
                _ => "mcpToolCall".to_string(),
            }
        }
        other => other
            .strip_suffix("ToolCall")
            .map(capitalize_first)
            .unwrap_or_else(|| other.to_string()),
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn extract_stream_tool_result_text(result_val: &Value) -> String {
    if let Some(success) = field(result_val, "success") {
        if let Some(stdout) = field_str(success, "stdout") {
            return stdout.to_string();
        }
        if let Some(content) = field_str(success, "content") {
            return content.to_string();
        }
        return extract_result_text(Some(success));
    }
    if let Some(err) = field(result_val, "error") {
        return extract_result_text(Some(err));
    }
    if let Some(rej) = field(result_val, "rejected") {
        return extract_result_text(Some(rej));
    }
    extract_result_text(Some(result_val))
}

fn extract_result_text(node: Option<&Value>) -> String {
    let Some(val) = node else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|item| item.as_str().or_else(|| field_str(item, "text")))
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if val.is_object() {
        if let Some(s) = field_str(val, "stdout")
            .or_else(|| field_str(val, "text"))
            .or_else(|| field_str(val, "message"))
            .or_else(|| field_str(val, "content"))
        {
            return s.to_string();
        }
    }
    sonic_rs::to_string(val).unwrap_or_default()
}

fn decode_json_or_clone(val: &Value) -> Value {
    if let Some(s) = val.as_str() {
        if let Ok(mut parsed) = sonic_rs::from_str::<Value>(s) {
            normalize_last_wins(&mut parsed);
            if parsed.is_object() {
                return parsed;
            }
        }
    }
    val.clone()
}

fn extract_session_meta(value: &Value, session: &mut CursorSession) {
    if session.session_id.is_none() {
        session.session_id = field_str(value, "session_id")
            .or_else(|| field_str(value, "conversation_id"))
            .or_else(|| field_str(value, "bcId"))
            .or_else(|| field_str(value, "agentId"))
            .map(str::to_string);
    }
    if session.cwd.is_none() {
        session.cwd = field_str(value, "cwd").map(str::to_string);
    }
    if session.model.is_none() {
        session.model = field_str(value, "model")
            .or_else(|| field(value, "message").and_then(|m| field_str(m, "model")))
            .map(str::to_string);
    }
    if session.version.is_none() {
        session.version = field_str(value, "cursor_version")
            .or_else(|| field_str(value, "version"))
            .map(str::to_string);
    }
    if field_bool(value, "is_subagent") || field_bool(value, "isSubagent") {
        session.is_subagent = true;
    }
}

fn extract_event_id(value: &Value) -> Option<String> {
    field_str(value, "uuid")
        .or_else(|| field_str(value, "bubbleId"))
        .or_else(|| field_str(value, "id"))
        .or_else(|| field_str(value, "message_id"))
        .map(str::to_string)
}

fn extract_timestamp(value: &Value) -> Option<DateTime<FixedOffset>> {
    for key in ["timestamp", "createdAt", "created_at", "ts", "timestamp_ms"] {
        let Some(node) = field(value, key) else {
            continue;
        };
        if let Some(s) = node.as_str() {
            if let Ok(dt) = parse_timestamp(s) {
                return Some(dt);
            }
        }
        if let Some(n) = node.as_i64() {
            let dt = if n > 10_000_000_000 {
                DateTime::from_timestamp_millis(n)
            } else {
                DateTime::from_timestamp(n, 0)
            };
            if let Some(utc) = dt {
                return Some(utc.fixed_offset());
            }
        }
    }
    None
}

fn extract_usage(node: Option<&Value>) -> Option<CursorUsage> {
    let val = node?;
    if !val.is_object() {
        return None;
    }
    let input_tokens = field_i64(val, "input_tokens")
        .or_else(|| field_i64(val, "prompt_tokens"))
        .unwrap_or(0);
    let output_tokens = field_i64(val, "output_tokens")
        .or_else(|| field_i64(val, "completion_tokens"))
        .unwrap_or(0);
    let cache_read_input_tokens = field_i64(val, "cache_read_input_tokens").unwrap_or(0);
    let cache_creation_input_tokens = field_i64(val, "cache_creation_input_tokens").unwrap_or(0);
    Some(CursorUsage {
        input_tokens,
        output_tokens,
        cache_read_input_tokens,
        cache_creation_input_tokens,
    })
}

fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn first_non_blank_line(bytes: &[u8]) -> Option<&[u8]> {
    let mut start = 0usize;
    for pos in memchr_iter(b'\n', bytes) {
        let line = &bytes[start..pos];
        if !line.iter().all(u8::is_ascii_whitespace) {
            return Some(line);
        }
        start = pos + 1;
    }
    let tail = &bytes[start..];
    (!tail.iter().all(u8::is_ascii_whitespace)).then_some(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_ide_jsonl_and_stream_json() {
        let ide = br#"{"role":"user","message":{"content":[{"type":"text","text":"hello"}]}}"#;
        assert_eq!(sniff_cursor_provider(ide), Some(Provider::CursorIde));

        let stream_init = br#"{"type":"system","subtype":"init","session_id":"sess-1","cwd":"/repo","model":"claude-4"}"#;
        assert_eq!(
            sniff_cursor_provider(stream_init),
            Some(Provider::CursorIde)
        );

        let stream_tool = br#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"ls"}}}}"#;
        assert_eq!(
            sniff_cursor_provider(stream_tool),
            Some(Provider::CursorIde)
        );
    }

    #[test]
    fn sniffs_cloud_formats() {
        let v0 = br#"{"id":"bc-1234","messages":[{"id":"m1","type":"user_message","text":"hi"}]}"#;
        assert_eq!(sniff_cursor_provider(v0), Some(Provider::CursorCloud));

        let sse = b"event: status\ndata: {\"status\":\"running\"}\n\nevent: assistant\ndata: {\"text\":\"hi\"}\n\n";
        assert_eq!(sniff_cursor_provider(sse), Some(Provider::CursorCloud));

        let arr = br#"[{"role":"user","content":"hi"},{"role":"assistant","content":"hello"}]"#;
        assert_eq!(sniff_cursor_provider(arr), Some(Provider::CursorCloud));
    }

    #[test]
    fn does_not_misclassify_claude_or_codex() {
        let cc = br#"{"type":"user","uuid":"u1","sessionId":"s1","timestamp":"2026-01-02T03:04:05Z","message":{"content":"hi"}}"#;
        assert_eq!(sniff_cursor_provider(cc), None);

        let cc_summary = br#"{"type":"summary","summary":"prior","leafUuid":"u1"}"#;
        assert_eq!(sniff_cursor_provider(cc_summary), None);

        let codex =
            br#"{"type":"session_meta","payload":{"id":"019b7000-0000-7000-8000-000000000001"}}"#;
        assert_eq!(sniff_cursor_provider(codex), None);
    }

    #[test]
    fn parses_cloud_sse_frames() {
        let sse = b"event: user\ndata: {\"text\":\"fix bug\",\"timestamp\":\"2026-12-02T10:00:00Z\"}\n\nevent: thinking\ndata: {\"text\":\"checking\"}\n\nevent: tool_call\ndata: {\"call_id\":\"c1\",\"name\":\"Shell\",\"input\":{\"command\":\"pytest\"}}\n\nevent: tool_result\ndata: {\"call_id\":\"c1\",\"output\":\"ok\",\"is_error\":false}\n\nevent: assistant\ndata: {\"text\":\"done\"}\n\nevent: done\ndata: [DONE]\n\n";
        let session = parse_cursor_remote("bc-test-1", sse, None);
        assert_eq!(session.provider, Provider::CursorCloud);
        assert_eq!(session.format, CursorFormat::CloudSseV1);
        assert_eq!(session.session_id.as_deref(), Some("bc-test-1"));
        assert_eq!(session.events.len(), 6);
    }
}
