use std::collections::HashSet;

use crate::activity::{ActivityOpts, PendingItem, PendingKind, SessionActivity};
use crate::cursor::parse::{CursorBlock, CursorEvent, CursorEventKind, CursorSession};
use crate::pystr;
use crate::types::matches_names;

#[derive(Debug, PartialEq, Eq)]
pub struct CursorProbe {
    pub has_tool_results: bool,
    pub terminal: bool,
    pub pending: Vec<PendingItem>,
    pub last_event_epoch: Option<i64>,
}

/// Conservative activity probe for Cursor IDE and Cloud Agent transcripts.
///
/// Cursor subagent transcripts may omit `tool_result` blocks and flush only on
/// checkpoints. When a transcript contains no `tool_result` entries at all, or
/// when assistant text or a terminal status follows a tool call, unanswered
/// regular tool calls are not flagged as `mid_tool` so hook consumers never
/// misfire on idle Cursor sessions.
pub fn session_probe(session: &CursorSession, opts: &ActivityOpts) -> CursorProbe {
    let last_event_epoch = session
        .events
        .iter()
        .filter_map(|e| e.timestamp)
        .map(|ts| ts.timestamp())
        .max();

    let has_tool_results = session.events.iter().any(event_has_tool_result);
    let turn_start = current_turn_start(&session.events);
    let turn = &session.events[turn_start..];

    let terminal = turn
        .iter()
        .rev()
        .any(|e| matches!(e.kind, CursorEventKind::Status { terminal: true, .. }));

    if terminal {
        return CursorProbe {
            has_tool_results,
            terminal: true,
            pending: Vec::new(),
            last_event_epoch,
        };
    }

    let mut answered: HashSet<&str> = HashSet::new();
    for event in turn {
        match &event.kind {
            CursorEventKind::ToolResult { call_id, .. } => {
                answered.insert(call_id.as_str());
            }
            CursorEventKind::User { blocks, .. } => {
                for b in blocks {
                    if let CursorBlock::ToolResult { tool_use_id, .. } = b {
                        answered.insert(tool_use_id.as_str());
                    }
                }
            }
            _ => {}
        }
    }

    let last_assistant_text_idx = turn.iter().rposition(event_has_non_empty_assistant_text);

    let mut seen: HashSet<String> = HashSet::new();
    let mut pending: Vec<PendingItem> = Vec::new();

    for (idx, event) in turn.iter().enumerate() {
        let progressed_past = last_assistant_text_idx.is_some_and(|text_idx| text_idx > idx);
        let calls: Vec<(&str, &str)> = match &event.kind {
            CursorEventKind::ToolCall { call_id, name, .. } => {
                vec![(call_id.as_str(), name.as_str())]
            }
            CursorEventKind::Assistant { blocks, .. } => blocks
                .iter()
                .filter_map(|b| match b {
                    CursorBlock::ToolUse { id, name, .. } => Some((id.as_str(), name.as_str())),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };

        for (call_id, name) in calls {
            if answered.contains(call_id) || progressed_past {
                continue;
            }
            if matches_names(name, &opts.human_facing_tools) {
                continue;
            }
            let kind = if matches_names(name, &opts.waiting_tools) {
                Some(PendingKind::WaitingTool)
            } else if has_tool_results {
                Some(PendingKind::MidTool)
            } else {
                None
            };
            if let Some(kind) = kind {
                if seen.insert(call_id.to_string()) {
                    pending.push(PendingItem {
                        tool_use_id: Some(call_id.to_string()),
                        name: name.to_string(),
                        kind,
                    });
                }
            }
        }
    }

    CursorProbe {
        has_tool_results,
        terminal: false,
        pending,
        last_event_epoch,
    }
}

pub fn cursor_session_activity(session: &CursorSession, opts: &ActivityOpts) -> SessionActivity {
    let probe = session_probe(session, opts);
    let is_waiting = probe
        .pending
        .iter()
        .any(|item| item.kind == PendingKind::WaitingTool);
    let mid_tool = probe
        .pending
        .iter()
        .any(|item| item.kind == PendingKind::MidTool);
    SessionActivity {
        is_waiting,
        mid_tool,
        pending: probe.pending,
        last_event_epoch: probe.last_event_epoch,
    }
}

fn current_turn_start(events: &[CursorEvent]) -> usize {
    events
        .iter()
        .rposition(|event| match &event.kind {
            CursorEventKind::User {
                text,
                blocks,
                is_meta,
            } => {
                if *is_meta {
                    return false;
                }
                let has_only_results = !blocks.is_empty()
                    && blocks
                        .iter()
                        .all(|b| matches!(b, CursorBlock::ToolResult { .. }));
                !has_only_results && !pystr::strip(text).is_empty()
            }
            _ => false,
        })
        .unwrap_or(0)
}

fn event_has_tool_result(event: &CursorEvent) -> bool {
    match &event.kind {
        CursorEventKind::ToolResult { .. } => true,
        CursorEventKind::User { blocks, .. } => blocks
            .iter()
            .any(|b| matches!(b, CursorBlock::ToolResult { .. })),
        _ => false,
    }
}

fn event_has_non_empty_assistant_text(event: &CursorEvent) -> bool {
    match &event.kind {
        CursorEventKind::Assistant { blocks, .. } => blocks.iter().any(|b| match b {
            CursorBlock::Text(t) => !pystr::strip(t).is_empty(),
            _ => false,
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cursor::parse::parse_cursor_bytes;

    #[test]
    fn subagent_without_tool_results_is_not_falsely_mid_tool() {
        let raw = concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"inspect files"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Read","input":{"path":"a.py"}}]}}"#,
            "\n",
        );
        let session = parse_cursor_bytes(raw.as_bytes());
        let act = cursor_session_activity(&session, &ActivityOpts::default());
        assert!(!act.mid_tool);
        assert!(!act.is_waiting);
        assert!(act.pending.is_empty());
    }

    #[test]
    fn session_with_tool_results_flags_trailing_unanswered_call() {
        let raw = concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"run checks"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Read","input":{"path":"a.py"}}]}}"#,
            "\n",
            r#"{"role":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","content":"ok"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c2","name":"Shell","input":{"command":"pytest"}}]}}"#,
            "\n",
        );
        let session = parse_cursor_bytes(raw.as_bytes());
        let act = cursor_session_activity(&session, &ActivityOpts::default());
        assert!(act.mid_tool);
        assert!(!act.is_waiting);
        assert_eq!(act.pending.len(), 1);
        assert_eq!(act.pending[0].name, "Shell");
    }

    #[test]
    fn assistant_text_after_tool_call_clears_mid_tool() {
        let raw = concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"run checks"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Read","input":{"path":"a.py"}}]}}"#,
            "\n",
            r#"{"role":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","content":"ok"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c2","name":"Shell","input":{"command":"pytest"}}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"All tests passed."}]}}"#,
            "\n",
        );
        let session = parse_cursor_bytes(raw.as_bytes());
        let act = cursor_session_activity(&session, &ActivityOpts::default());
        assert!(!act.mid_tool);
        assert!(act.pending.is_empty());
    }

    #[test]
    fn ask_question_is_human_facing_not_mid_tool() {
        let raw = concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"help"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c1","name":"Read","input":{"path":"a.py"}}]}}"#,
            "\n",
            r#"{"role":"user","message":{"content":[{"type":"tool_result","tool_use_id":"c1","content":"ok"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"tool_use","id":"c2","name":"AskQuestion","input":{"questions":[]}}]}}"#,
            "\n",
        );
        let session = parse_cursor_bytes(raw.as_bytes());
        let act = cursor_session_activity(&session, &ActivityOpts::default());
        assert!(!act.mid_tool);
        assert!(!act.is_waiting);
    }

    #[test]
    fn terminal_result_event_clears_pending() {
        let raw = concat!(
            r#"{"type":"system","subtype":"init","session_id":"s1","cwd":"/repo"}"#,
            "\n",
            r#"{"type":"user","session_id":"s1","message":{"role":"user","content":"go"}}"#,
            "\n",
            r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"echo 1"}}}}"#,
            "\n",
            r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"shellToolCall":{"args":{"command":"echo 1"},"result":{"success":{"stdout":"1"}}}}}"#,
            "\n",
            r#"{"type":"tool_call","subtype":"started","call_id":"c2","tool_call":{"shellToolCall":{"args":{"command":"echo 2"}}}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","session_id":"s1"}"#,
            "\n",
        );
        let session = parse_cursor_bytes(raw.as_bytes());
        let act = cursor_session_activity(&session, &ActivityOpts::default());
        assert!(!act.mid_tool);
        assert!(act.pending.is_empty());
    }
}
