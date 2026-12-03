pub mod discovery;
pub mod lower;
pub mod parse;
pub mod probe;

pub use discovery::{
    cloud_transcripts_root, discover, discover_cloud, is_cursor_subagent_path, projects_root,
    resolve, subagent_paths, subagents_of, CursorTranscript,
};
pub use lower::{lower, lower_with_context, CursorLowering};
pub use parse::{
    parse_cursor_bytes, parse_cursor_remote, sniff_cursor_provider, CursorBlock, CursorEvent,
    CursorEventKind, CursorFormat, CursorSession, CursorUsage,
};
pub use probe::{cursor_session_activity, session_probe, CursorProbe};
