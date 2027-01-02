use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use sonic_rs::{JsonContainerTrait, JsonValueTrait, Value};

use crate::render::{human_size, Json};
use crate::value::{field, field_str};

const STREAM_BUF_BYTES: usize = 64 * 1024;
const SHRINK_LINE_THRESHOLD: usize = 256 * 1024;
const DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SourceLoad {
    pub count: u64,
    pub bytes: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TranscriptLoad {
    pub starts: u64,
    pub compactions: u64,
    pub turns: u64,
    pub start: BTreeMap<String, SourceLoad>,
    pub compaction: BTreeMap<String, SourceLoad>,
    pub per_turn: BTreeMap<String, SourceLoad>,
    resumed: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadReport {
    pub files: u64,
    pub starts: u64,
    pub compactions: u64,
    pub turns: u64,
    pub start: BTreeMap<String, SourceLoad>,
    pub compaction: BTreeMap<String, SourceLoad>,
    pub per_turn: BTreeMap<String, SourceLoad>,
}

impl LoadReport {
    pub fn merge(&mut self, load: TranscriptLoad) {
        self.files += 1;
        self.starts += load.starts;
        self.compactions += load.compactions;
        self.turns += load.turns;
        merge_map(&mut self.start, load.start);
        merge_map(&mut self.compaction, load.compaction);
        merge_map(&mut self.per_turn, load.per_turn);
    }
}

pub fn approx_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(4)
}

fn avg_u64(total: u64, denom: u64) -> u64 {
    if denom == 0 {
        0
    } else {
        (total + denom / 2) / denom
    }
}

fn merge_map(target: &mut BTreeMap<String, SourceLoad>, incoming: BTreeMap<String, SourceLoad>) {
    for (source, load) in incoming {
        let entry = target.entry(source).or_default();
        entry.count += load.count;
        entry.bytes += load.bytes;
    }
}

fn add_load(target: &mut BTreeMap<String, SourceLoad>, source: &str, count: u64, bytes: u64) {
    if bytes == 0 {
        return;
    }
    if let Some(entry) = target.get_mut(source) {
        entry.count += count;
        entry.bytes += bytes;
    } else {
        target.insert(source.to_string(), SourceLoad { count, bytes });
    }
}

pub fn scan_path(path: &Path) -> io::Result<TranscriptLoad> {
    let file = File::open(path)?;
    scan_reader(BufReader::with_capacity(STREAM_BUF_BYTES, file))
}

pub fn scan_reader<R: BufRead>(mut reader: R) -> io::Result<TranscriptLoad> {
    let mut load = TranscriptLoad::default();
    let mut line = Vec::with_capacity(STREAM_BUF_BYTES);
    let mut saw_record = false;
    let mut saw_prompt_snapshot = false;

    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let trimmed = trim_ascii(&line);
        if trimmed.is_empty() {
            continue;
        }
        let kind = sonic_rs::get_from_slice(trimmed, &["type"]).ok();
        let Some(kind_str) = kind.as_ref().and_then(JsonValueTrait::as_str) else {
            continue;
        };
        saw_record = true;
        match kind_str {
            "system" => scan_system_line(trimmed, &mut load, &mut saw_prompt_snapshot),
            "user" => scan_user_line(trimmed, &mut load),
            "attachment" => scan_attachment_line(trimmed, &mut load, &mut saw_prompt_snapshot),
            _ => {}
        }
        if line.capacity() > SHRINK_LINE_THRESHOLD {
            line.clear();
            line.shrink_to(STREAM_BUF_BYTES);
        }
    }

    if saw_record {
        load.starts = 1;
    }
    Ok(load)
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes[start..]
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |i| start + i + 1);
    &bytes[start..end]
}

fn scan_system_line(trimmed: &[u8], load: &mut TranscriptLoad, saw_snapshot: &mut bool) {
    let subtype = sonic_rs::get_from_slice(trimmed, &["subtype"]).ok();
    match subtype.as_ref().and_then(JsonValueTrait::as_str) {
        Some("compact_boundary") => {
            load.compactions += 1;
            *saw_snapshot = false;
        }
        Some("stop_hook_summary") => {
            if sonic_rs::get_from_slice(trimmed, &["hookAdditionalContext"]).is_err() {
                return;
            }
            let Ok(record) = sonic_rs::from_slice::<Value>(trimmed) else {
                return;
            };
            let items = field(&record, "hookAdditionalContext");
            if let Some(items) = items.and_then(JsonContainerTrait::as_array) {
                let mut count = 0u64;
                let mut bytes = 0u64;
                for item in items.iter() {
                    if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                        count += 1;
                        bytes += s.len() as u64;
                    }
                }
                add_load(&mut load.per_turn, "Stop", count, bytes);
            }
        }
        _ => {}
    }
}

fn field_is_true(trimmed: &[u8], key: &str) -> bool {
    sonic_rs::get_from_slice(trimmed, &[key]).is_ok_and(|v| v.as_bool() == Some(true))
}

fn is_non_empty_json_string(raw: &str) -> bool {
    if raw.len() <= 2 {
        return false;
    }
    sonic_rs::from_str::<String>(raw).is_ok_and(|s| !s.trim().is_empty())
}

fn scan_user_line(trimmed: &[u8], load: &mut TranscriptLoad) {
    if field_is_true(trimmed, "isCompactSummary") {
        let Ok(record) = sonic_rs::from_slice::<Value>(trimmed) else {
            return;
        };
        let bytes = field(&record, "message")
            .and_then(|msg| field(msg, "content"))
            .map_or(0, content_bytes);
        let target = if load.compactions == 0 {
            &mut load.start
        } else {
            &mut load.compaction
        };
        add_load(target, "compact_summary", 1, bytes);
        return;
    }

    if field_is_true(trimmed, "isMeta") {
        return;
    }
    let Ok(content) = sonic_rs::get_from_slice(trimmed, &["message", "content"]) else {
        return;
    };
    let raw = content.as_raw_str();
    if raw.starts_with('"') {
        if is_non_empty_json_string(raw) {
            load.turns += 1;
        }
    } else if raw.starts_with('[') {
        for block in sonic_rs::to_array_iter(raw).flatten() {
            let block_raw = block.as_raw_str();
            let is_text = sonic_rs::get_from_str(block_raw, &["type"])
                .is_ok_and(|ty| ty.as_str() == Some("text"));
            if is_text
                && sonic_rs::get_from_str(block_raw, &["text"])
                    .is_ok_and(|text| is_non_empty_json_string(text.as_raw_str()))
            {
                load.turns += 1;
                break;
            }
        }
    }
}

fn scan_attachment_line(trimmed: &[u8], load: &mut TranscriptLoad, saw_snapshot: &mut bool) {
    let att_type = sonic_rs::get_from_slice(trimmed, &["attachment", "type"]).ok();
    let Some(att_type) = att_type.as_ref().and_then(JsonValueTrait::as_str) else {
        return;
    };
    if let Some(source) = sonic_rs::get_from_slice(trimmed, &["attachment", "hookName"])
        .ok()
        .and_then(|name| name.as_str().and_then(|n| n.strip_prefix("SessionStart:")).map(|s| s == "resume"))
    {
        load.resumed = source;
    }
    if matches!(
        att_type,
        "queued_command"
            | "deferred_tools_record"
            | "session_context"
            | "command_permissions"
            | "goal_status"
            | "session_cron_carry"
            | "thinking_drop"
            | "hook_blocking_error"
            | "hook_non_blocking_error"
            | "hook_cancelled"
            | "async_hook_response"
    ) {
        return;
    }
    if att_type == "hook_success" {
        let has_rendered = sonic_rs::get_from_slice(trimmed, &["rendered"]).is_ok();
        let has_content = sonic_rs::get_from_slice(trimmed, &["attachment", "content"])
            .is_ok_and(|v| v.as_raw_str().starts_with('"') && v.as_raw_str().len() > 2);
        if !has_rendered && !has_content {
            return;
        }
    }
    if att_type == "prompt_snapshot" && *saw_snapshot {
        return;
    }

    let Ok(record) = sonic_rs::from_slice::<Value>(trimmed) else {
        return;
    };
    let Some(att) = field(&record, "attachment") else {
        return;
    };
    let in_start = load.compactions == 0;
    let rendered = rendered_bytes(&record);

    match att_type {
        "instructions" => {
            let bytes = rendered.unwrap_or_else(|| sum_object_str_field(att, "files", "content"));
            add_epoch(load, in_start, "instructions", bytes);
        }
        "skill_listing" => {
            let bytes = rendered.unwrap_or_else(|| field_str_len(att, "content"));
            add_epoch(load, in_start, "skill_listing", bytes);
        }
        "agent_listing_delta" => {
            let bytes = rendered.unwrap_or_else(|| sum_str_array(att, "addedLines"));
            add_epoch(load, in_start, "agent_listing", bytes);
        }
        "deferred_tools_delta" => {
            let bytes = rendered.unwrap_or_else(|| {
                let lines = sum_str_array(att, "addedLines");
                if lines > 0 {
                    lines
                } else {
                    sum_str_array(att, "addedNames")
                }
            });
            add_epoch(load, in_start, "deferred_tools", bytes);
        }
        "mcp_instructions_delta" => {
            let bytes = rendered.unwrap_or_else(|| sum_str_array(att, "addedBlocks"));
            add_epoch(load, in_start, "mcp_instructions", bytes);
        }
        "output_style_instructions" => {
            let bytes = rendered.unwrap_or_else(|| {
                field(att, "style").map_or(0, |style| field_str_len(style, "prompt"))
            });
            add_epoch(load, in_start, "output_style", bytes);
        }
        "invoked_skills" => {
            if let Some(skills) = field(att, "skills").and_then(JsonContainerTrait::as_array) {
                for skill in skills.iter() {
                    let name = field_str(skill, "name").unwrap_or("unknown");
                    let bytes = field_str_len(skill, "content");
                    let source = format!("invoked_skill:{name}");
                    add_epoch(load, in_start, &source, bytes);
                }
            }
        }
        "prompt_snapshot" => {
            let bytes = system_prompt_bytes(att);
            if bytes > 0 {
                *saw_snapshot = true;
                add_epoch(load, in_start, "system_prompt", bytes);
            }
        }
        "environment" => {
            let bytes = rendered.unwrap_or_else(|| field_str_len(att, "snapshot"));
            add_epoch(load, in_start, "environment", bytes);
        }
        "model" => {
            let bytes = rendered.unwrap_or_else(|| field_str_len(att, "text"));
            add_epoch(load, in_start, "model", bytes);
        }
        "auto_mode" | "date" | "compact_file_reference" | "task_status" => {
            if let Some(bytes) = rendered {
                add_epoch(load, in_start, att_type, bytes);
            }
        }
        "output_style" => {
            let bytes = rendered.unwrap_or_else(|| field_str_len(att, "turnReminder"));
            add_load(&mut load.per_turn, "output_style_reminder", 1, bytes);
        }
        "critical_system_reminder" | "silent_turn_reminder" => {
            let bytes = reminder_bytes(att, rendered);
            add_load(&mut load.per_turn, att_type, 1, bytes);
        }
        "task_reminder" | "edited_text_file" => {
            let bytes = reminder_bytes(att, rendered);
            add_load(&mut load.per_turn, att_type, 1, bytes);
        }
        "hook_additional_context" => {
            let bytes = rendered.unwrap_or_else(|| string_or_array_bytes(field(att, "content")));
            record_hook(load, in_start, &record, att, bytes);
        }
        "hook_success" => {
            let bytes = rendered.unwrap_or_else(|| field_str_len(att, "content"));
            record_hook(load, in_start, &record, att, bytes);
        }
        other => {
            if let Some(bytes) = rendered {
                add_epoch(load, in_start, other, bytes);
            }
        }
    }
}

fn reminder_bytes(att: &Value, rendered: Option<u64>) -> u64 {
    rendered.unwrap_or_else(|| {
        let content = field_str_len(att, "content");
        if content > 0 {
            content
        } else {
            field_str_len(att, "text")
        }
    })
}

fn add_epoch(load: &mut TranscriptLoad, in_start: bool, source: &str, bytes: u64) {
    let target = if in_start {
        &mut load.start
    } else {
        &mut load.compaction
    };
    add_load(target, source, 1, bytes);
}

fn record_hook(
    load: &mut TranscriptLoad,
    in_start: bool,
    record: &Value,
    attachment: &Value,
    bytes: u64,
) {
    if bytes == 0 {
        return;
    }
    let label = hook_label(record, attachment);
    if is_session_start_hook(attachment) && !load.resumed {
        let source = format!("hook:{label}");
        add_epoch(load, in_start, &source, bytes);
    } else {
        add_load(&mut load.per_turn, &label, 1, bytes);
    }
}

fn is_session_start_hook(att: &Value) -> bool {
    field_str(att, "hookEvent") == Some("SessionStart")
        || field_str(att, "hookName").is_some_and(|name| name.starts_with("SessionStart"))
}

fn hook_label(record: &Value, att: &Value) -> String {
    let plugin = non_empty_str(att, "plugin")
        .or_else(|| non_empty_str(att, "pluginName"))
        .or_else(|| non_empty_str(record, "plugin"))
        .or_else(|| non_empty_str(record, "pluginName"));
    let name = non_empty_str(att, "hookName").or_else(|| non_empty_str(att, "hookEvent"));
    match (plugin, name) {
        (Some(p), Some(n)) if !n.contains(p) => format!("{p}:{n}"),
        (Some(_), Some(n)) | (None, Some(n)) => n.to_string(),
        (Some(p), None) => p.to_string(),
        (None, None) => "hook".to_string(),
    }
}

fn non_empty_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    field_str(value, key).filter(|s| !s.is_empty())
}

fn field_str_len(value: &Value, key: &str) -> u64 {
    field_str(value, key).map_or(0, |s| s.len() as u64)
}

fn rendered_bytes(record: &Value) -> Option<u64> {
    let items = field(record, "rendered")?.as_array()?;
    let mut total = 0u64;
    for item in items.iter() {
        if let Some(content) = field(item, "content") {
            total += content_bytes(content);
        }
    }
    (total > 0).then_some(total)
}

fn content_bytes(content: &Value) -> u64 {
    if let Some(s) = content.as_str() {
        return s.len() as u64;
    }
    let Some(blocks) = content.as_array() else {
        return 0;
    };
    let mut total = 0u64;
    for block in blocks.iter() {
        if let Some(text) = field_str(block, "text") {
            total += text.len() as u64;
        }
    }
    total
}

fn sum_str_items(items: &sonic_rs::Array) -> u64 {
    items
        .iter()
        .filter_map(JsonValueTrait::as_str)
        .map(|s| s.len() as u64)
        .sum()
}

fn string_or_array_bytes(value: Option<&Value>) -> u64 {
    let Some(value) = value else {
        return 0;
    };
    if let Some(s) = value.as_str() {
        return s.len() as u64;
    }
    let Some(items) = value.as_array() else {
        return 0;
    };
    sum_str_items(items)
}

fn sum_str_array(value: &Value, key: &str) -> u64 {
    field(value, key)
        .and_then(JsonContainerTrait::as_array)
        .map_or(0, sum_str_items)
}

fn sum_object_str_field(value: &Value, array_key: &str, item_key: &str) -> u64 {
    field(value, array_key)
        .and_then(JsonContainerTrait::as_array)
        .map_or(0, |items| {
            items.iter().map(|x| field_str_len(x, item_key)).sum()
        })
}

fn system_prompt_bytes(att: &Value) -> u64 {
    let Some(sp) = field(att, "systemPrompt") else {
        return 0;
    };
    if let Some(s) = sp.as_str() {
        return s.len() as u64;
    }
    let Some(items) = sp.as_array() else {
        return 0;
    };
    items
        .iter()
        .filter_map(JsonValueTrait::as_str)
        .filter(|s| *s != DYNAMIC_BOUNDARY)
        .map(|s| s.len() as u64)
        .sum()
}

fn sorted_sources(map: &BTreeMap<String, SourceLoad>) -> Vec<(&str, &SourceLoad)> {
    let mut rows: Vec<(&str, &SourceLoad)> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
    rows.sort_by(|a, b| b.1.bytes.cmp(&a.1.bytes).then(a.0.cmp(b.0)));
    rows
}

fn label_width(rows: &[(&str, &SourceLoad)]) -> usize {
    rows.iter()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or(6)
        .max(6)
}

fn section_json(map: &BTreeMap<String, SourceLoad>, denom: u64) -> Json {
    let rows = sorted_sources(map);
    let total_bytes: u64 = rows.iter().map(|(_, v)| v.bytes).sum();
    let total_tokens = approx_tokens(total_bytes);
    let avg_bytes = avg_u64(total_bytes, denom);
    let avg_tokens = approx_tokens(avg_bytes);
    let sources = rows
        .into_iter()
        .map(|(source, load)| {
            let row_avg = avg_u64(load.bytes, denom);
            Json::Obj(vec![
                ("source".into(), Json::Str(source.to_string())),
                ("count".into(), Json::UInt(load.count)),
                ("bytes".into(), Json::UInt(load.bytes)),
                ("tokens".into(), Json::UInt(approx_tokens(load.bytes))),
                ("avg_bytes".into(), Json::UInt(row_avg)),
                ("avg_tokens".into(), Json::UInt(approx_tokens(row_avg))),
            ])
        })
        .collect();
    Json::Obj(vec![
        ("total_bytes".into(), Json::UInt(total_bytes)),
        ("total_tokens".into(), Json::UInt(total_tokens)),
        ("avg_bytes".into(), Json::UInt(avg_bytes)),
        ("avg_tokens".into(), Json::UInt(avg_tokens)),
        ("sources".into(), Json::Arr(sources)),
    ])
}

pub fn load_json(report: &LoadReport) -> Json {
    let start = section_json(&report.start, report.starts);
    let compaction = section_json(&report.compaction, report.compactions);
    let per_turn = section_json(&report.per_turn, report.turns);
    Json::Obj(vec![
        ("files".into(), Json::UInt(report.files)),
        ("starts".into(), Json::UInt(report.starts)),
        ("compactions".into(), Json::UInt(report.compactions)),
        ("turns".into(), Json::UInt(report.turns)),
        ("start".into(), start),
        ("compaction".into(), compaction),
        ("per_turn".into(), per_turn),
    ])
}

pub fn render_load(report: &LoadReport) -> String {
    let mut lines = vec![format!(
        "files {}  starts {}  compactions {}  turns {}",
        report.files, report.starts, report.compactions, report.turns
    )];

    if !report.start.is_empty() {
        lines.push(String::new());
        render_epoch_section(
            &mut lines,
            "session start",
            "avg/start",
            &report.start,
            report.starts,
        );
    }

    if !report.compaction.is_empty() {
        lines.push(String::new());
        render_epoch_section(
            &mut lines,
            "compaction",
            "avg/compact",
            &report.compaction,
            report.compactions,
        );
    }

    if !report.per_turn.is_empty() {
        lines.push(String::new());
        render_per_turn_section(&mut lines, &report.per_turn, report.turns);
    }

    lines.join("\n")
}

fn render_epoch_section(
    lines: &mut Vec<String>,
    title: &str,
    avg_header: &str,
    map: &BTreeMap<String, SourceLoad>,
    denom: u64,
) {
    let rows = sorted_sources(map);
    let total_bytes: u64 = rows.iter().map(|(_, v)| v.bytes).sum();
    let width = label_width(&rows);

    if denom <= 1 {
        lines.push(format!("{title} ({denom})"));
        lines.push(format!(
            "  {:<width$}  {:>9}  {:>9}",
            "source", "bytes", "~tokens"
        ));
        for (source, load) in &rows {
            lines.push(format!(
                "  {source:<width$}  {:>9}  {:>9}",
                human_size(load.bytes),
                approx_tokens(load.bytes)
            ));
        }
        lines.push(format!(
            "  {:<width$}  {:>9}  {:>9}",
            "total",
            human_size(total_bytes),
            approx_tokens(total_bytes)
        ));
    } else {
        lines.push(format!("{title} ({denom})"));
        lines.push(format!(
            "  {:<width$}  {:>11}  {:>9}  {:>9}",
            "source", avg_header, "~tokens", "total"
        ));
        for (source, load) in &rows {
            let avg = avg_u64(load.bytes, denom);
            lines.push(format!(
                "  {source:<width$}  {:>11}  {:>9}  {:>9}",
                human_size(avg),
                approx_tokens(avg),
                human_size(load.bytes)
            ));
        }
        let total_avg = avg_u64(total_bytes, denom);
        lines.push(format!(
            "  {:<width$}  {:>11}  {:>9}  {:>9}",
            "total",
            human_size(total_avg),
            approx_tokens(total_avg),
            human_size(total_bytes)
        ));
    }
}

fn render_per_turn_section(
    lines: &mut Vec<String>,
    sources: &BTreeMap<String, SourceLoad>,
    turns: u64,
) {
    let rows = sorted_sources(sources);
    let total_count: u64 = rows.iter().map(|(_, v)| v.count).sum();
    let total_bytes: u64 = rows.iter().map(|(_, v)| v.bytes).sum();
    let width = label_width(&rows);

    lines.push(format!("per turn ({turns} turns)"));
    lines.push(format!(
        "  {:<width$}  {:>6}  {:>9}  {:>9}  {:>9}",
        "source", "count", "total", "avg/turn", "~tok/turn"
    ));
    for (source, load) in &rows {
        let avg = avg_u64(load.bytes, turns);
        lines.push(format!(
            "  {source:<width$}  {:>6}  {:>9}  {:>9}  {:>9}",
            load.count,
            human_size(load.bytes),
            human_size(avg),
            approx_tokens(avg)
        ));
    }
    let total_avg = avg_u64(total_bytes, turns);
    lines.push(format!(
        "  {:<width$}  {:>6}  {:>9}  {:>9}  {:>9}",
        "total",
        total_count,
        human_size(total_bytes),
        human_size(total_avg),
        approx_tokens(total_avg)
    ));
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn resume_session_start_hook_is_per_turn_not_start() {
        let fixture = concat!(
            r#"{"type":"attachment","attachment":{"type":"hook_success","hookName":"SessionStart:startup","hookEvent":"SessionStart","content":""}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"hook_additional_context","hookName":"SessionStart","hookEvent":"SessionStart","content":["aaaa"]}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"hook_success","hookName":"SessionStart:resume","hookEvent":"SessionStart","content":""}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"hook_additional_context","hookName":"SessionStart","hookEvent":"SessionStart","content":["bbbbbbbb"]}}"#,
            "\n",
        );
        let load = scan_reader(Cursor::new(fixture.as_bytes())).unwrap();

        assert_eq!(load.starts, 1);
        assert_eq!(load.start["hook:SessionStart"].bytes, 4);
        assert_eq!(load.per_turn["SessionStart"].bytes, 8);
    }

    #[test]
    fn scans_start_compaction_per_skill_and_per_turn_hooks() {
        let fixture = include_str!("../../../../tests/testdata/load_fixture.jsonl");
        let load = scan_reader(Cursor::new(fixture.as_bytes())).unwrap();

        assert_eq!(load.starts, 1);
        assert_eq!(load.compactions, 1);
        assert_eq!(load.turns, 2);

        assert_eq!(load.start["instructions"].bytes, 600);
        assert_eq!(load.start["skill_listing"].bytes, 320);
        assert_eq!(load.start["agent_listing"].bytes, 240);
        assert_eq!(load.start["deferred_tools"].bytes, 160);
        assert_eq!(load.start["mcp_instructions"].bytes, 200);
        assert_eq!(load.start["output_style"].bytes, 120);
        assert_eq!(load.start["hook:SessionStart"].bytes, 80);

        assert_eq!(load.compaction["compact_summary"].bytes, 500);
        assert_eq!(load.compaction["instructions"].bytes, 600);
        assert_eq!(load.compaction["invoked_skill:alpha"].bytes, 280);
        assert_eq!(load.compaction["invoked_skill:beta"].bytes, 160);
        assert_eq!(load.compaction["skill_listing"].bytes, 320);

        assert_eq!(load.per_turn["UserPromptSubmit"].count, 2);
        assert_eq!(load.per_turn["UserPromptSubmit"].bytes, 160);
        assert_eq!(load.per_turn["linter:PostToolUse:Bash"].count, 1);
        assert_eq!(load.per_turn["linter:PostToolUse:Bash"].bytes, 120);
        assert_eq!(load.per_turn["output_style_reminder"].count, 2);
        assert_eq!(load.per_turn["output_style_reminder"].bytes, 80);

        let mut report = LoadReport::default();
        report.merge(load);
        let rendered = render_load(&report);
        assert!(rendered.contains("files 1  starts 1  compactions 1  turns 2"));
        assert!(rendered.contains("invoked_skill:alpha"));
        assert!(rendered.contains("linter:PostToolUse:Bash"));
        let json = load_json(&report).dumps();
        assert!(json.contains("\"total_bytes\":1720"));
        assert!(json.contains("\"total_tokens\":430"));
        assert!(json.contains("\"total_bytes\":1860"));
        assert!(json.contains("\"total_tokens\":465"));
    }

    #[test]
    fn aggregates_averages_across_multiple_transcripts() {
        let fixture = include_str!("../../../../tests/testdata/load_fixture.jsonl");
        let a = scan_reader(Cursor::new(fixture.as_bytes())).unwrap();
        let b = scan_reader(Cursor::new(fixture.as_bytes())).unwrap();
        let mut report = LoadReport::default();
        report.merge(a);
        report.merge(b);

        assert_eq!(report.files, 2);
        assert_eq!(report.starts, 2);
        assert_eq!(report.compactions, 2);
        assert_eq!(report.turns, 4);
        assert_eq!(report.start["instructions"].bytes, 1200);
        let rendered = render_load(&report);
        assert!(rendered.contains("avg/start"));
        assert!(rendered.contains("avg/compact"));
        let json = load_json(&report).dumps();
        assert!(json.contains("\"avg_bytes\":1720"));
        assert!(json.contains("\"avg_bytes\":1860"));
    }
}
