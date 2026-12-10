use std::collections::{HashMap, HashSet};

use chrono::{DateTime, FixedOffset};
use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};

use crate::protocol::{interrupt_marker, is_agent_injection};

const TEXT_SEPARATOR: &str = " ";

/// Serializes a retained payload with its base64 bodies elided, since one image can outgrow the
/// 1 MiB frame a snapshot record has to cross.
struct WireValue<'a>(&'a Value);

impl Serialize for WireValue<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(items) = self.0.as_array() {
            let mut seq = serializer.serialize_seq(Some(items.len()))?;
            for item in items.iter() {
                seq.serialize_element(&WireValue(item))?;
            }
            return seq.end();
        }
        let Some(fields) = self.0.as_object() else {
            return self.0.serialize(serializer);
        };
        let base64_source = self.0.get("type").and_then(JsonValueTrait::as_str) == Some("base64");
        let mut map = serializer.serialize_map(Some(fields.len()))?;
        for (name, value) in fields.iter() {
            match value.as_str() {
                Some(payload) if name == "base64" || (name == "data" && base64_source) => {
                    map.serialize_entry(name, &format!("<elided {} bytes>", payload.len()))?;
                }
                _ => map.serialize_entry(name, &WireValue(value))?,
            }
        }
        map.end()
    }
}

fn wire_value<S: Serializer>(value: &Value, serializer: S) -> Result<S::Ok, S::Error> {
    WireValue(value).serialize(serializer)
}

fn wire_value_opt<S: Serializer>(value: &Option<Value>, serializer: S) -> Result<S::Ok, S::Error> {
    value.as_ref().map(WireValue).serialize(serializer)
}

/// Envelope metadata shared by the conversational entry kinds (user, assistant,
/// system). Mode and Other entries carry no envelope on disk.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntryMeta {
    pub uuid: String,
    pub parent_uuid: Option<String>,
    pub session_id: String,
    // Representation-blocked divergence (accepted, e0ab2411): an offset-less timestamp or a
    // non-string cwd fails / reads None vs Python's preserve. P3: inherit; do not widen.
    pub timestamp: DateTime<FixedOffset>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub version: Option<String>,
    pub is_sidechain: bool,
    pub is_meta: bool,
    pub entrypoint: Option<String>,
    pub is_compact_summary: bool,
    pub is_visible_in_transcript_only: bool,
    pub user_type: Option<String>,
    pub slug: Option<String>,
}

/// The plugin/skill/MCP attribution of an assistant turn, present only when the
/// entry carries at least one of the four attribution fields.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attribution {
    pub plugin: Option<String>,
    pub skill: Option<String>,
    pub mcp_server: Option<String>,
    pub mcp_tool: Option<String>,
}

/// The upstream API error an assistant turn failed with, present only when the
/// entry's ``isApiErrorMessage`` flag is set.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiError {
    pub error: Option<String>,
    pub status: Option<i64>,
    pub details: Option<String>,
}

/// One AskUserQuestion round, lifted from a tool-use input's ``questions``
/// array. Questions without string text are dropped — ``answered_pairs``
/// (mining/signals.py) never anchors them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub question: String,
    pub header: Option<String>,
    pub multi_select: bool,
    pub labels: Vec<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolUseBlock {
    pub id: String,
    pub name: String,
    pub run_in_background: Option<bool>,
    pub subagent_type: Option<String>,
    /// The target file, when the input names one (mining denial evidence).
    pub file_path: Option<String>,
    /// The AskUserQuestion rounds, when the input carries a questions array.
    pub questions: Option<Vec<Question>>,
    /// The verbatim input payload; Python receives it exactly as written.
    pub input: Value,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultBlock {
    pub tool_use_id: String,
    pub content: String,
    pub is_error: bool,
    /// Computed at parse time from the payload's ``isAsync`` marker (parser.py parse_user_blocks).
    pub is_async: bool,
    /// The record-level ``toolUseResult`` payload verbatim; Python receives it exactly as written.
    #[serde(serialize_with = "wire_value_opt")]
    pub tool_use_result: Option<Value>,
    /// The tool-denial kind, computed at parse time (parser.py parse_tool_result_block): the
    /// record-level ``toolDenialKind`` when present, else ``user-rejected`` for a legacy-banner
    /// error block, else None.
    pub denial_kind: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackBlock {
    pub from_model: String,
    pub to_model: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ContentBlock {
    Text(String),
    Thinking(String),
    ToolUse(ToolUseBlock),
    ToolResult(ToolResultBlock),
    Fallback(FallbackBlock),
    Other { ty: String, raw: Value },
}

/// A user message body: the plain-string content verbatim, or its parsed blocks
/// in document order (text and tool_result blocks; other kinds are dropped, as
/// in the Python parser).
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum UserContent {
    Plain(String),
    Blocks(Vec<ContentBlock>),
}

impl UserContent {
    /// The joined text the Python model carries: the plain content verbatim, or
    /// the space-joined text blocks.
    pub fn text(&self) -> String {
        match self {
            UserContent::Plain(s) => s.clone(),
            UserContent::Blocks(blocks) => joined_text(blocks),
        }
    }

    pub(crate) fn text_len(&self) -> usize {
        match self {
            UserContent::Plain(s) => s.len(),
            UserContent::Blocks(blocks) => joined_text_len(blocks),
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserEntry {
    pub meta: EntryMeta,
    pub content: UserContent,
    pub prompt_id: Option<String>,
    pub prompt_source: Option<String>,
    pub queue_priority: Option<String>,
    pub image_paste_ids: Option<Vec<i64>>,
    pub source_tool_use_id: Option<String>,
    pub source_tool_assistant_uuid: Option<String>,
    pub mcp_meta: Option<Value>,
    pub permission_mode: Option<String>,
    pub interrupted_message_id: Option<String>,
    pub turn_origin: Option<String>,
    pub scheduled_task_id: Option<String>,
    pub scheduled_fire_id: Option<String>,
    pub wakeup_source: Option<String>,
    pub origin: Option<Value>,
    pub turn_prompt_id: Option<String>,
    pub is_scheduled_fire: bool,
}

impl UserEntry {
    pub fn blocks(&self) -> &[ContentBlock] {
        match &self.content {
            UserContent::Plain(_) => &[],
            UserContent::Blocks(blocks) => blocks,
        }
    }

    pub fn tool_results(&self) -> impl Iterator<Item = &ToolResultBlock> {
        self.blocks().iter().filter_map(|b| match b {
            ContentBlock::ToolResult(tr) => Some(tr),
            _ => None,
        })
    }

    pub fn interrupted(&self) -> bool {
        interrupt_marker(&self.content.text()).is_some() || self.interrupted_message_id.is_some()
    }

    pub fn is_agent_injected(&self) -> bool {
        is_agent_injection(&self.content.text())
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantEntry {
    pub meta: EntryMeta,
    pub model: String,
    pub blocks: Vec<ContentBlock>,
    pub stop_reason: Option<String>,
    pub usage: Option<Usage>,
    pub request_id: Option<String>,
    pub forked_from: Option<String>,
    pub attribution: Option<Attribution>,
    pub api_error: Option<ApiError>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookInfo {
    pub command: String,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopHookSummary {
    pub hook_count: Option<i64>,
    pub hook_infos: Vec<HookInfo>,
    pub hook_errors: Vec<String>,
    pub hook_additional_context: Vec<String>,
    pub prevented_continuation: bool,
    pub stop_reason: Option<String>,
    pub has_output: bool,
    pub tool_use_id: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreservedSegment {
    pub head_uuid: Option<String>,
    pub anchor_uuid: Option<String>,
    pub tail_uuid: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreservedMessages {
    pub anchor_uuid: Option<String>,
    pub uuids: Vec<String>,
    pub all_uuids: Vec<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactBoundary {
    pub trigger: Option<String>,
    pub pre_tokens: Option<i64>,
    pub post_tokens: Option<i64>,
    pub duration_ms: Option<i64>,
    pub cumulative_dropped_tokens: Option<i64>,
    pub pre_compact_discovered_tools: Vec<String>,
    pub preserved_segment: Option<PreservedSegment>,
    pub preserved_messages: Option<PreservedMessages>,
    pub logical_parent_uuid: Option<String>,
    pub precomputed: Option<bool>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnDuration {
    pub duration_ms: Option<i64>,
    pub message_count: Option<i64>,
    pub pending_workflow_count: Option<i64>,
    pub pending_background_agent_count: Option<i64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRefusalFallback {
    pub api_refusal_category: Option<String>,
    pub api_refusal_explanation: Option<String>,
    pub trigger: Option<String>,
    pub direction: Option<String>,
    pub original_model: Option<String>,
    pub fallback_model: Option<String>,
    pub retracted_message_uuids: Vec<String>,
    pub refused_user_message_uuid: Option<String>,
}

/// The typed detail of a system entry. Recognized subtypes carry their typed
/// struct; every other subtype carries the full record verbatim under `Other`,
/// so no system entry is lossy.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum SystemDetail {
    StopHookSummary(StopHookSummary),
    CompactBoundary(CompactBoundary),
    TurnDuration(TurnDuration),
    ModelRefusalFallback(ModelRefusalFallback),
    Other(Value),
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SystemEntry {
    pub meta: EntryMeta,
    pub subtype: String,
    pub content: Option<String>,
    pub level: Option<String>,
    pub detail: SystemDetail,
}

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ModeChannel {
    Mode,
    PermissionMode,
}

impl ModeChannel {
    pub fn as_str(&self) -> &'static str {
        match self {
            ModeChannel::Mode => "mode",
            ModeChannel::PermissionMode => "permission-mode",
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeEntry {
    pub session_id: String,
    pub channel: ModeChannel,
    pub value: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherEntry {
    pub ty: String,
    /// The full decoded payload, passed through to Python verbatim.
    #[serde(serialize_with = "wire_value")]
    pub raw: Value,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookSuccess {
    pub hook_name: Option<String>,
    pub hook_event: Option<String>,
    pub tool_use_id: Option<String>,
    pub command: Option<String>,
    pub content: Option<String>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookBlockingError {
    pub hook_name: Option<String>,
    pub hook_event: Option<String>,
    pub tool_use_id: Option<String>,
    pub blocking_error: Option<Value>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookNonBlockingError {
    pub hook_name: Option<String>,
    pub hook_event: Option<String>,
    pub tool_use_id: Option<String>,
    pub command: Option<String>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookCancelled {
    pub hook_name: Option<String>,
    pub hook_event: Option<String>,
    pub tool_use_id: Option<String>,
    pub command: Option<String>,
    pub duration_ms: Option<i64>,
    pub timed_out: Option<bool>,
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookAdditionalContext {
    pub hook_name: Option<String>,
    pub hook_event: Option<String>,
    pub tool_use_id: Option<String>,
    pub content: Vec<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsyncHookResponse {
    pub hook_name: Option<String>,
    pub hook_event: Option<String>,
    pub process_id: Option<String>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub exit_code: Option<i64>,
    pub response: Option<Value>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueuedCommand {
    pub prompt: Option<String>,
    pub command_mode: Option<String>,
    pub origin: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeferredToolsDelta {
    pub added_names: Vec<String>,
    pub removed_names: Vec<String>,
    pub raw: Value,
}

/// The typed detail of an attachment entry. Recognized attachment types carry
/// their typed struct; every other type carries the full record verbatim under
/// `Other`, so no attachment entry is lossy.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AttachmentDetail {
    HookSuccess(HookSuccess),
    HookBlockingError(HookBlockingError),
    HookNonBlockingError(HookNonBlockingError),
    HookCancelled(HookCancelled),
    HookAdditionalContext(HookAdditionalContext),
    AsyncHookResponse(AsyncHookResponse),
    QueuedCommand(QueuedCommand),
    DeferredToolsDelta(DeferredToolsDelta),
    Other(#[serde(serialize_with = "wire_value")] Value),
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentEntry {
    pub meta: EntryMeta,
    pub attachment_type: String,
    pub detail: AttachmentDetail,
}

pub const SYNTHETIC_MODEL: &str = "<synthetic>";

/// One parsed JSONL transcript line. Each line is parsed exactly once into this
/// model; Python objects are materialized from it afterwards.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Entry {
    User(UserEntry),
    Assistant(AssistantEntry),
    System(SystemEntry),
    Mode(ModeEntry),
    Other(OtherEntry),
    Attachment(AttachmentEntry),
}

impl Entry {
    pub fn meta(&self) -> Option<&EntryMeta> {
        match self {
            Entry::User(u) => Some(&u.meta),
            Entry::Assistant(a) => Some(&a.meta),
            Entry::System(s) => Some(&s.meta),
            Entry::Attachment(a) => Some(&a.meta),
            Entry::Mode(_) | Entry::Other(_) => None,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Entry::Mode(m) => Some(&m.session_id),
            _ => self.meta().map(|m| m.session_id.as_str()),
        }
    }

    pub fn blocks(&self) -> &[ContentBlock] {
        match self {
            Entry::User(user) => user.blocks(),
            Entry::Assistant(a) => &a.blocks,
            _ => &[],
        }
    }

    pub fn tool_uses(&self) -> impl Iterator<Item = &ToolUseBlock> {
        self.blocks().iter().filter_map(|b| match b {
            ContentBlock::ToolUse(tu) => Some(tu),
            _ => None,
        })
    }

    pub fn tool_results(&self) -> impl Iterator<Item = &ToolResultBlock> {
        self.blocks().iter().filter_map(|b| match b {
            ContentBlock::ToolResult(tr) => Some(tr),
            _ => None,
        })
    }
}

/// The ``tool_use_id -> ToolUseBlock`` join over a parsed transcript
/// (filterspec.py tool_uses), last-write-wins on duplicate ids to match the
/// Python dict comprehension.
pub fn tool_use_index<'a>(
    entries: impl IntoIterator<Item = &'a Entry>,
) -> HashMap<&'a str, &'a ToolUseBlock> {
    entries
        .into_iter()
        .flat_map(Entry::tool_uses)
        .map(|tu| (tu.id.as_str(), tu))
        .collect()
}

/// matches_names (tools.py matches_names): exact membership, or the ``<tool>``
/// segment of an ``mcp__<server>__<tool>`` name (via toolcall::mcp_parts) — or that
/// segment's registered ``behaves_like`` gate. The alias closure is load-bearing: the probe
/// path (session_activity_probe waiting_tools) passes raw, un-expanded names, so a registered
/// MCP tool whose spec behaves_like ``Edit`` must still match ``{"Edit"}``.
pub fn matches_names(actual: &str, names: &HashSet<String>) -> bool {
    names.contains(actual)
        || crate::toolcall::mcp_parts(actual).is_some_and(|(_, tool)| {
            names.contains(tool)
                || crate::toolcall::mcp_tool_alias(tool).is_some_and(|b| names.contains(&b))
        })
}

/// Python `round(dt.timestamp() * 1000)`: half-even over the float product.
pub fn epoch_ms(dt: DateTime<FixedOffset>) -> i64 {
    ((dt.timestamp_micros() as f64 / 1_000_000.0) * 1000.0).round_ties_even() as i64
}

fn text_blocks(blocks: &[ContentBlock]) -> impl Iterator<Item = &str> + Clone {
    blocks.iter().filter_map(|b| match b {
        ContentBlock::Text(t) => Some(t.as_str()),
        _ => None,
    })
}

/// The space-joined text of the ``Text`` blocks — the ``text`` field of the
/// Python ``AssistantEvent``/``PrintMessage``.
pub fn joined_text(blocks: &[ContentBlock]) -> String {
    let mut output = String::with_capacity(joined_text_len(blocks));
    for (index, text) in text_blocks(blocks).enumerate() {
        if index > 0 {
            output.push_str(TEXT_SEPARATOR);
        }
        output.push_str(text);
    }
    output
}

pub(crate) fn joined_text_len(blocks: &[ContentBlock]) -> usize {
    let texts = text_blocks(blocks);
    texts.clone().map(str::len).sum::<usize>()
        + texts.count().saturating_sub(1) * TEXT_SEPARATOR.len()
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheCreation {
    pub ephemeral_5m_input_tokens: i64,
    pub ephemeral_1h_input_tokens: i64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerToolUse {
    pub web_search_requests: i64,
    pub web_fetch_requests: i64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    // Representation-blocked divergence (accepted, e0ab2411): an out-of-i64 or -0 token count
    // fails the file vs Python's preserve. P3: inherit; do not widen. See EntryMeta.
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub cache_creation: Option<CacheCreation>,
    pub service_tier: Option<String>,
    pub inference_geo: Option<String>,
    pub server_tool_use: Option<ServerToolUse>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub web_search_requests: i64,
    pub cost_usd: f64,
    pub context_window: i64,
    pub max_output_tokens: i64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub name: String,
    pub status: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    pub name: String,
    pub path: String,
    pub source: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitInfo {
    pub mcp_servers: Vec<McpServer>,
    pub plugins: Vec<Plugin>,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PrintBody {
    User(UserContent),
    Assistant {
        model: Option<String>,
        blocks: Vec<ContentBlock>,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintMessage {
    pub body: PrintBody,
    pub id: Option<String>,
    pub usage: Option<Usage>,
    pub uuid: Option<String>,
    pub session_id: String,
}

/// A parsed ``--print`` envelope: the result element plus the optional init
/// element and the conversational messages.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrintResult {
    pub total_cost_usd: f64,
    pub model_usage: Vec<(String, ModelUsage)>,
    pub usage: Usage,
    pub structured_output: Option<Value>,
    pub num_turns: i64,
    pub is_error: bool,
    pub result: Option<String>,
    pub session_id: String,
    pub fast_mode_state: Option<String>,
    pub stop_reason: Option<String>,
    pub permission_denials: Vec<Value>,
    pub init: Option<InitInfo>,
    pub messages: Vec<PrintMessage>,
}
