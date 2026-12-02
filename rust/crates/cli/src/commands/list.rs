//! cli.py `list`.

use std::path::{Path, PathBuf};

use cc_transcript_core::codex::discovery::{
    discover as discover_codex, sessions_root, RolloutFile,
};
use cc_transcript_core::cursor::discovery::{
    cloud_transcripts_root, discover as discover_cursor, discover_cloud as discover_cursor_cloud,
    projects_root as cursor_projects_root, CursorTranscript,
};
use cc_transcript_core::discovery::mtime_secs;
use cc_transcript_core::render::{display_path, human_size, Json};
use chrono::{DateTime, Local};

use crate::output::{click_error, CliExit, Out};
use crate::target::{discover as discover_claude, require_dir};
use crate::DiscoveryOpts;

const USAGE: &str = "cc-transcript list [OPTIONS]";
const HELP_PATH: &str = "cc-transcript list";

enum ListRow {
    Claude {
        path: PathBuf,
        mtime: f64,
        size: u64,
    },
    Codex {
        rollout: RolloutFile,
        mtime: f64,
        size: u64,
    },
    Cursor {
        transcript: CursorTranscript,
        provider: &'static str,
        mtime: f64,
        size: u64,
    },
}

impl ListRow {
    fn mtime(&self) -> f64 {
        match self {
            ListRow::Claude { mtime, .. }
            | ListRow::Codex { mtime, .. }
            | ListRow::Cursor { mtime, .. } => *mtime,
        }
    }

    fn path(&self) -> &Path {
        match self {
            ListRow::Claude { path, .. } => path,
            ListRow::Codex { rollout, .. } => &rollout.path,
            ListRow::Cursor { transcript, .. } => &transcript.path,
        }
    }

    fn json(&self) -> String {
        match self {
            ListRow::Claude { path, mtime, size } => Json::Obj(vec![
                (
                    "path".into(),
                    Json::Str(path.to_string_lossy().into_owned()),
                ),
                ("mtime".into(), Json::Float(*mtime)),
                ("size".into(), Json::UInt(*size)),
            ])
            .dumps(),
            ListRow::Codex {
                rollout,
                mtime,
                size,
            } => Json::Obj(vec![
                (
                    "path".into(),
                    Json::Str(rollout.path.to_string_lossy().into_owned()),
                ),
                ("mtime".into(), Json::Float(*mtime)),
                ("size".into(), Json::UInt(*size)),
                ("session_id".into(), Json::Str(rollout.session_id.clone())),
                ("compressed".into(), Json::Bool(rollout.compressed)),
            ])
            .dumps(),
            ListRow::Cursor {
                transcript,
                provider,
                mtime,
                size,
            } => Json::Obj(vec![
                (
                    "path".into(),
                    Json::Str(transcript.path.to_string_lossy().into_owned()),
                ),
                ("mtime".into(), Json::Float(*mtime)),
                ("size".into(), Json::UInt(*size)),
                ("provider".into(), Json::Str((*provider).into())),
                (
                    "session_id".into(),
                    Json::Str(transcript.session_id.clone()),
                ),
                ("project".into(), Json::Str(transcript.project.clone())),
                ("is_subagent".into(), Json::Bool(transcript.is_subagent)),
            ])
            .dumps(),
        }
    }

    fn text(&self) -> String {
        match self {
            ListRow::Claude { path, mtime, size } => format!(
                "{} {:>8} {}",
                local_minute(*mtime),
                human_size(*size),
                display_path(&path.to_string_lossy())
            ),
            ListRow::Codex {
                rollout,
                mtime,
                size,
            } => {
                let marker = if rollout.compressed {
                    " [compressed]"
                } else {
                    ""
                };
                format!(
                    "{} {:>8} {} {}{}",
                    local_minute(*mtime),
                    human_size(*size),
                    rollout.session_id,
                    display_path(&rollout.path.to_string_lossy()),
                    marker,
                )
            }
            ListRow::Cursor {
                transcript,
                mtime,
                size,
                ..
            } => {
                let marker = if transcript.is_subagent {
                    " [subagent]"
                } else {
                    ""
                };
                format!(
                    "{} {:>8} {} {}{}",
                    local_minute(*mtime),
                    human_size(*size),
                    transcript.session_id,
                    display_path(&transcript.path.to_string_lossy()),
                    marker,
                )
            }
        }
    }
}

fn local_minute(mtime: f64) -> String {
    let secs = mtime.floor();
    let nanos = ((mtime - secs) * 1e9) as u32;
    let utc = DateTime::from_timestamp(secs as i64, nanos).expect("mtime in range");
    utc.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

fn claude_rows(root: &Path, discovery: &DiscoveryOpts) -> Result<Vec<ListRow>, CliExit> {
    discover_claude(
        root,
        discovery.project.as_deref(),
        discovery.contains.as_deref(),
    )
    .into_iter()
    .map(|transcript| {
        Ok(ListRow::Claude {
            path: transcript.path,
            mtime: transcript.mtime,
            size: transcript.size,
        })
    })
    .collect()
}

fn codex_rows(root: &Path, contains: Option<&str>) -> Result<Vec<ListRow>, CliExit> {
    discover_codex(root)
        .into_iter()
        .filter(|rollout| {
            contains
                .filter(|needle| !needle.is_empty())
                .is_none_or(|needle| {
                    rollout
                        .path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().contains(needle))
                })
        })
        .map(|rollout| {
            let metadata = std::fs::metadata(&rollout.path)
                .map_err(|e| click_error(&format!("{}: {e}", rollout.path.display())))?;
            Ok(ListRow::Codex {
                mtime: mtime_secs(&metadata),
                size: metadata.len(),
                rollout,
            })
        })
        .collect()
}

fn cursor_rows(
    transcripts: Vec<CursorTranscript>,
    provider: &'static str,
    project: Option<&str>,
    contains: Option<&str>,
) -> Result<Vec<ListRow>, CliExit> {
    transcripts
        .into_iter()
        .filter(|transcript| {
            project.is_none_or(|needle| transcript.project.contains(needle))
                && contains
                    .filter(|needle| !needle.is_empty())
                    .is_none_or(|needle| {
                        transcript
                            .path
                            .file_name()
                            .is_some_and(|name| name.to_string_lossy().contains(needle))
                            || transcript.session_id.contains(needle)
                    })
        })
        .map(|transcript| {
            let metadata = std::fs::metadata(&transcript.path)
                .map_err(|e| click_error(&format!("{}: {e}", transcript.path.display())))?;
            Ok(ListRow::Cursor {
                mtime: mtime_secs(&metadata),
                size: metadata.len(),
                provider,
                transcript,
            })
        })
        .collect()
}

fn scope(roots: &[&Path]) -> String {
    let parts: Vec<String> = roots
        .iter()
        .map(|root| display_path(&root.to_string_lossy()))
        .collect();
    parts.join(" and ")
}

pub fn run(
    discovery: &DiscoveryOpts,
    provider: &str,
    codex_root: Option<&Path>,
    cursor_root: Option<&Path>,
    json: bool,
) -> Result<(), CliExit> {
    let mut claude_dir: Option<PathBuf> = None;
    let mut codex_dir: Option<PathBuf> = None;
    let mut cursor_ide_dir: Option<PathBuf> = None;
    let mut cursor_cloud_dir: Option<PathBuf> = None;
    let mut explicit_cursor = false;

    match provider {
        "claude" => {
            claude_dir = Some(discovery.validated_root(USAGE, HELP_PATH)?);
        }
        "codex" => {
            let root = sessions_root(codex_root);
            require_dir(&root, "'--codex-root'", USAGE, HELP_PATH)?;
            codex_dir = Some(root);
        }
        "cursor" | "cursor_ide" => {
            let root = cursor_projects_root(cursor_root);
            require_dir(&root, "'--cursor-root'", USAGE, HELP_PATH)?;
            cursor_ide_dir = Some(root);
            explicit_cursor = true;
        }
        "cursor_cloud" => {
            let root = cloud_transcripts_root(cursor_root);
            require_dir(&root, "'--cursor-root'", USAGE, HELP_PATH)?;
            cursor_cloud_dir = Some(root);
            explicit_cursor = true;
        }
        "all" => {
            claude_dir = Some(discovery.validated_root(USAGE, HELP_PATH)?);
            let codex_path = sessions_root(codex_root);
            require_dir(&codex_path, "'--codex-root'", USAGE, HELP_PATH)?;
            codex_dir = Some(codex_path);
            if let Some(explicit) = cursor_root {
                require_dir(explicit, "'--cursor-root'", USAGE, HELP_PATH)?;
                cursor_ide_dir = Some(explicit.to_path_buf());
                explicit_cursor = true;
            } else {
                let default_cursor = cursor_projects_root(None);
                if default_cursor.is_dir() {
                    cursor_ide_dir = Some(default_cursor);
                }
            }
        }
        _ => unreachable!("clap validates providers"),
    }

    let mut rows = Vec::new();
    let mut scope_roots: Vec<&Path> = Vec::new();
    if let Some(root) = claude_dir.as_deref() {
        rows.extend(claude_rows(root, discovery)?);
        scope_roots.push(root);
    }
    if let Some(root) = codex_dir.as_deref() {
        rows.extend(codex_rows(root, discovery.contains.as_deref())?);
        scope_roots.push(root);
    }
    if let Some(root) = cursor_ide_dir.as_deref() {
        let found = cursor_rows(
            discover_cursor(root),
            "cursor_ide",
            discovery.project.as_deref(),
            discovery.contains.as_deref(),
        )?;
        let include_in_scope = explicit_cursor || !found.is_empty();
        rows.extend(found);
        if include_in_scope {
            scope_roots.push(root);
        }
    }
    if let Some(root) = cursor_cloud_dir.as_deref() {
        rows.extend(cursor_rows(
            discover_cursor_cloud(root),
            "cursor_cloud",
            discovery.project.as_deref(),
            discovery.contains.as_deref(),
        )?);
        scope_roots.push(root);
    }

    rows.sort_by(|a, b| {
        b.mtime()
            .partial_cmp(&a.mtime())
            .expect("mtimes are finite")
            .then_with(|| a.path().cmp(b.path()))
    });
    let total = rows.len();
    if let Some(limit) = discovery.effective_limit() {
        rows.truncate(limit);
    }

    let mut out = Out::new();
    if json {
        out.lines(rows.iter().map(ListRow::json))?;
        return out.finish();
    }
    out.lines(rows.iter().map(ListRow::text))?;
    let count = if rows.len() == total {
        total.to_string()
    } else {
        format!("{} of {total}", rows.len())
    };
    out.line(&format!(
        "{count} transcripts under {}",
        scope(&scope_roots)
    ))?;
    out.finish()
}
