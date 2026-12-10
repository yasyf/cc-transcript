use chrono::{DateTime, FixedOffset};
use sha2::{Digest, Sha256};
use sonic_rs::{JsonValueTrait, Value};

use crate::cursor::parse::{CursorBlock, CursorEvent, CursorEventKind, CursorSession, CursorUsage};
use crate::parse::parse_questions;
use crate::types::{
    AssistantEntry, ContentBlock, Entry, EntryMeta, OtherEntry, ToolResultBlock, ToolUseBlock,
    Usage, UserContent, UserEntry,
};
use crate::value::{field, field_str};

const UUID_NAMESPACE: &str = "cc-transcript-cursor";
const MODEL_PLACEHOLDER: &str = "unknown";
const SESSION_PLACEHOLDER: &str = "cursor-session";

#[derive(Debug)]
pub struct CursorLowering {
    pub entries: Vec<Entry>,
}

pub fn lower(session: &CursorSession) -> CursorLowering {
    lower_with_context(session, None, None)
}

pub fn lower_with_context(
    session: &CursorSession,
    session_id_override: Option<&str>,
    fallback_timestamp: Option<DateTime<FixedOffset>>,
) -> CursorLowering {
    let session_id = session_id_override
        .or(session.session_id.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or(SESSION_PLACEHOLDER);
    let default_ts = fallback_timestamp
        .or(session.fallback_timestamp)
        .unwrap_or_else(epoch_zero);
    let default_model = session
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(MODEL_PLACEHOLDER);

    let mut entries = Vec::with_capacity(session.events.len());
    let mut last_ts = default_ts;
    let mut prev_uuid: Option<String> = None;

    for event in &session.events {
        let ts = event.timestamp.unwrap_or(last_ts);
        last_ts = ts;
        let uuid = event_uuid(session_id, event);
        let model = event
            .model
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(default_model)
            .to_string();

        let meta = make_meta(
            uuid.clone(),
            prev_uuid.clone(),
            session_id,
            ts,
            session.cwd.as_deref(),
            session.version.as_deref(),
            session.is_subagent,
            false,
        );

        let entry = lower_event(event, meta, model);
        if entry.meta().is_some() {
            prev_uuid = Some(uuid);
        }
        entries.push(entry);
    }

    CursorLowering { entries }
}

fn lower_event(event: &CursorEvent, mut meta: EntryMeta, model: String) -> Entry {
    match &event.kind {
        CursorEventKind::User {
            text,
            blocks,
            is_meta,
        } => {
            meta.is_meta = *is_meta;
            let content = if blocks.is_empty() {
                UserContent::Plain(text.clone())
            } else {
                let lowered: Vec<ContentBlock> = blocks.iter().map(lower_block).collect();
                UserContent::Blocks(lowered)
            };
            user_entry(content, meta)
        }
        CursorEventKind::Assistant {
            blocks,
            stop_reason,
            usage,
        } => Entry::Assistant(AssistantEntry {
            meta,
            model,
            blocks: blocks.iter().map(lower_block).collect(),
            stop_reason: stop_reason.clone(),
            usage: usage.as_ref().map(lower_usage),
            request_id: None,
            forked_from: None,
            attribution: None,
            api_error: None,
        }),
        CursorEventKind::ToolCall {
            call_id,
            name,
            input,
        } => Entry::Assistant(AssistantEntry {
            meta,
            model,
            blocks: vec![ContentBlock::ToolUse(make_tool_use(
                call_id.clone(),
                name.clone(),
                input.clone(),
            ))],
            stop_reason: Some("tool_use".to_string()),
            usage: None,
            request_id: None,
            forked_from: None,
            attribution: None,
            api_error: None,
        }),
        CursorEventKind::ToolResult {
            call_id,
            content,
            is_error,
            raw,
        } => user_entry(
            UserContent::Blocks(vec![ContentBlock::ToolResult(ToolResultBlock {
                tool_use_id: call_id.clone(),
                content: content.clone(),
                is_error: *is_error,
                is_async: false,
                tool_use_result: raw.clone(),
                denial_kind: None,
            })]),
            meta,
        ),
        CursorEventKind::Thinking { text } => Entry::Assistant(AssistantEntry {
            meta,
            model,
            blocks: vec![ContentBlock::Thinking(text.clone())],
            stop_reason: None,
            usage: None,
            request_id: None,
            forked_from: None,
            attribution: None,
            api_error: None,
        }),
        CursorEventKind::Status { status, raw, .. } => Entry::Other(OtherEntry {
            ty: format!("cursor_{status}"),
            raw: raw.clone(),
        }),
        CursorEventKind::Other { ty, raw } => Entry::Other(OtherEntry {
            ty: ty.clone(),
            raw: raw.clone(),
        }),
    }
}

fn lower_block(block: &CursorBlock) -> ContentBlock {
    match block {
        CursorBlock::Text(text) => ContentBlock::Text(text.clone()),
        CursorBlock::Thinking(text) => ContentBlock::Thinking(text.clone()),
        CursorBlock::ToolUse { id, name, input } => {
            ContentBlock::ToolUse(make_tool_use(id.clone(), name.clone(), input.clone()))
        }
        CursorBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            raw,
        } => ContentBlock::ToolResult(ToolResultBlock {
            tool_use_id: tool_use_id.clone(),
            content: content.clone(),
            is_error: *is_error,
            is_async: false,
            tool_use_result: raw.clone(),
            denial_kind: None,
        }),
    }
}

fn make_tool_use(id: String, name: String, input: Value) -> ToolUseBlock {
    let run_in_background = field(&input, "run_in_background").and_then(JsonValueTrait::as_bool);
    let subagent_type = field_str(&input, "subagent_type")
        .or_else(|| field_str(&input, "agent_type"))
        .map(str::to_string);
    let file_path = field_str(&input, "file_path")
        .or_else(|| field_str(&input, "path"))
        .or_else(|| field_str(&input, "target_file"))
        .map(str::to_string);
    let questions = parse_questions(&input);
    ToolUseBlock {
        id,
        name,
        run_in_background,
        subagent_type,
        file_path,
        questions,
        input,
    }
}

fn lower_usage(u: &CursorUsage) -> Usage {
    Usage {
        input_tokens: u.input_tokens,
        output_tokens: u.output_tokens,
        cache_read_input_tokens: u.cache_read_input_tokens,
        cache_creation_input_tokens: u.cache_creation_input_tokens,
        cache_creation: None,
        service_tier: None,
        inference_geo: None,
        server_tool_use: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_meta(
    uuid: String,
    parent_uuid: Option<String>,
    session_id: &str,
    timestamp: DateTime<FixedOffset>,
    cwd: Option<&str>,
    version: Option<&str>,
    is_sidechain: bool,
    is_meta: bool,
) -> EntryMeta {
    EntryMeta {
        uuid,
        parent_uuid,
        session_id: session_id.to_string(),
        timestamp,
        cwd: cwd.map(str::to_string),
        git_branch: None,
        version: version.map(str::to_string),
        is_sidechain,
        is_meta,
        entrypoint: None,
        is_compact_summary: false,
        is_visible_in_transcript_only: false,
        user_type: None,
        slug: None,
    }
}

fn user_entry(content: UserContent, meta: EntryMeta) -> Entry {
    Entry::User(UserEntry {
        meta,
        content,
        prompt_id: None,
        prompt_source: None,
        queue_priority: None,
        image_paste_ids: None,
        source_tool_use_id: None,
        source_tool_assistant_uuid: None,
        mcp_meta: None,
        permission_mode: None,
        interrupted_message_id: None,
        turn_origin: None,
        scheduled_task_id: None,
        scheduled_fire_id: None,
        wakeup_source: None,
        origin: None,
        turn_prompt_id: None,
        is_scheduled_fire: false,
    })
}

fn event_uuid(session_id: &str, event: &CursorEvent) -> String {
    let mut hasher = Sha256::new();
    hasher.update(UUID_NAMESPACE.as_bytes());
    hasher.update(b":");
    hasher.update(session_id.as_bytes());
    hasher.update(b":");
    if let Some(id) = &event.id {
        hasher.update(id.as_bytes());
    }
    hasher.update(b":");
    hasher.update(event.line_index.to_string().as_bytes());
    let digest = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3],
        b[4], b[5],
        b[6], b[7],
        b[8], b[9],
        b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

fn epoch_zero() -> DateTime<FixedOffset> {
    DateTime::from_timestamp(0, 0)
        .expect("unix epoch")
        .fixed_offset()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::parse::{parse_cursor_bytes, parse_cursor_remote};

    #[test]
    fn lowers_ide_jsonl_to_native_entries() {
        let raw = concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"list files"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"thinking","thinking":"run shell"},{"type":"tool_use","id":"call_1","name":"Shell","input":{"command":"ls -la"}}]}}"#,
            "\n",
            r#"{"role":"user","message":{"content":[{"type":"tool_result","tool_use_id":"call_1","content":"README.md"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"Found README.md"}]}}"#,
            "\n",
        );
        let session = parse_cursor_bytes(raw.as_bytes());
        let lowered = lower(&session);
        assert_eq!(lowered.entries.len(), 4);
        assert!(matches!(lowered.entries[0], Entry::User(_)));
        assert!(matches!(lowered.entries[1], Entry::Assistant(_)));
        assert!(matches!(lowered.entries[2], Entry::User(_)));
        assert!(matches!(lowered.entries[3], Entry::Assistant(_)));
        if let Entry::Assistant(a) = &lowered.entries[1] {
            assert_eq!(a.blocks.len(), 2);
            assert!(matches!(&a.blocks[1], ContentBlock::ToolUse(tu) if tu.name == "Shell"));
        }
    }

    #[test]
    fn lowers_cloud_v0_conversation_with_bc_id() {
        let raw = r#"{"id":"bc-abc-123","messages":[{"id":"m1","type":"user_message","text":"hello"},{"id":"m2","type":"assistant_message","text":"world"}]}"#;
        let session = parse_cursor_remote("bc-abc-123", raw.as_bytes(), None);
        let lowered = lower(&session);
        assert_eq!(lowered.entries.len(), 2);
        assert_eq!(lowered.entries[0].meta().unwrap().session_id, "bc-abc-123");
    }
}
