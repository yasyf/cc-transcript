use std::fs;
use std::path::{Path, PathBuf};

use crate::discovery::mtime_secs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorTranscript {
    pub path: PathBuf,
    pub session_id: String,
    pub project: String,
    pub is_subagent: bool,
    pub parent_session_id: Option<String>,
}

pub fn projects_root(root: Option<&Path>) -> PathBuf {
    root.map(Path::to_path_buf).unwrap_or_else(|| {
        std::env::home_dir()
            .expect("a home directory resolves via HOME or the pwd database")
            .join(".cursor")
            .join("projects")
    })
}

pub fn cloud_transcripts_root(root: Option<&Path>) -> PathBuf {
    root.map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/tmp/cursor/cloud-agent-transcripts"))
}

pub fn discover(root: &Path) -> Vec<CursorTranscript> {
    if !root.exists() {
        return Vec::new();
    }
    let mut found: Vec<(f64, CursorTranscript)> = Vec::new();
    let Ok(projects) = fs::read_dir(root) else {
        return Vec::new();
    };
    for project_entry in projects.flatten() {
        let Ok(ft) = project_entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let project = project_entry.file_name().to_string_lossy().into_owned();
        let transcripts_dir = project_entry.path().join("agent-transcripts");
        if !transcripts_dir.is_dir() {
            continue;
        }
        collect_agent_transcripts(&transcripts_dir, &project, &mut found);
    }
    sort_newest_first(&mut found);
    found.into_iter().map(|(_, item)| item).collect()
}

pub fn discover_cloud(root: &Path) -> Vec<CursorTranscript> {
    if !root.exists() {
        return Vec::new();
    }
    let mut found: Vec<(f64, CursorTranscript)> = Vec::new();
    walk_cloud(root, root, &mut found);
    sort_newest_first(&mut found);
    found.into_iter().map(|(_, item)| item).collect()
}

pub fn resolve(session_id: &str, root: &Path) -> Option<PathBuf> {
    let found = discover(root);
    if let Some(item) = found.iter().find(|item| item.session_id == session_id) {
        return fs::canonicalize(&item.path).ok();
    }
    if let Ok(env_path) = std::env::var("CURSOR_TRANSCRIPT_PATH") {
        let path = PathBuf::from(env_path);
        if path.is_file() && path.file_stem().and_then(|s| s.to_str()) == Some(session_id) {
            return fs::canonicalize(&path).ok();
        }
    }
    None
}

pub fn subagents_of(session_id: &str, root: &Path) -> Vec<CursorTranscript> {
    discover(root)
        .into_iter()
        .filter(|item| item.is_subagent && item.parent_session_id.as_deref() == Some(session_id))
        .collect()
}

pub fn is_cursor_subagent_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.ends_with(".jsonl") || name.starts_with("._") {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    parent.file_name().and_then(|n| n.to_str()) == Some("subagents")
        && parent
            .parent()
            .and_then(|conv| conv.parent())
            .and_then(|dir| dir.file_name())
            .and_then(|n| n.to_str())
            == Some("agent-transcripts")
}

pub fn subagent_paths(path: &Path) -> Vec<PathBuf> {
    let Some(parent) = path.parent() else {
        return Vec::new();
    };
    let subagents_dir = parent.join("subagents");
    if !subagents_dir.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&subagents_dir) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".jsonl") && !n.starts_with("._"))
        })
        .collect();
    found.sort_by(|a, b| {
        a.as_os_str()
            .as_encoded_bytes()
            .cmp(b.as_os_str().as_encoded_bytes())
    });
    found
}

fn collect_agent_transcripts(dir: &Path, project: &str, out: &mut Vec<(f64, CursorTranscript)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            let conv_id = entry.file_name().to_string_lossy().into_owned();
            if conv_id.starts_with('.') {
                continue;
            }
            let main_file = path.join(format!("{conv_id}.jsonl"));
            if main_file.is_file() {
                push_transcript(
                    main_file,
                    conv_id.clone(),
                    project.to_string(),
                    false,
                    None,
                    out,
                );
            }
            let sub_dir = path.join("subagents");
            if sub_dir.is_dir() {
                if let Ok(sub_entries) = fs::read_dir(&sub_dir) {
                    for sub in sub_entries.flatten() {
                        let sub_path = sub.path();
                        let Some(name) = sub_path.file_name().and_then(|n| n.to_str()) else {
                            continue;
                        };
                        if !name.ends_with(".jsonl") || name.starts_with("._") {
                            continue;
                        }
                        if let Some(stem) = name.strip_suffix(".jsonl").map(str::to_string) {
                            push_transcript(
                                sub_path,
                                stem,
                                project.to_string(),
                                true,
                                Some(conv_id.clone()),
                                out,
                            );
                        }
                    }
                }
            }
        } else if let Some(stem) = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|name| name.ends_with(".jsonl") && !name.starts_with("._"))
            .and_then(|name| name.strip_suffix(".jsonl"))
            .map(str::to_string)
        {
            push_transcript(path, stem, project.to_string(), false, None, out);
        }
    }
}

fn walk_cloud(root: &Path, dir: &Path, out: &mut Vec<(f64, CursorTranscript)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            walk_cloud(root, &path, out);
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()) != Some("transcript.json") {
            continue;
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        let Some(session_id) = parent
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let project = parent
            .parent()
            .and_then(|p| p.strip_prefix(root).ok())
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "cloud".to_string());
        push_transcript(path, session_id, project, false, None, out);
    }
}

fn push_transcript(
    path: PathBuf,
    session_id: String,
    project: String,
    is_subagent: bool,
    parent_session_id: Option<String>,
    out: &mut Vec<(f64, CursorTranscript)>,
) {
    let Ok(meta) = fs::metadata(&path) else {
        return;
    };
    out.push((
        mtime_secs(&meta),
        CursorTranscript {
            path,
            session_id,
            project,
            is_subagent,
            parent_session_id,
        },
    ));
}

fn sort_newest_first(items: &mut [(f64, CursorTranscript)]) {
    items.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .expect("mtimes are finite")
            .then_with(|| a.1.path.cmp(&b.1.path))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn touch(root: &Path, rel: &str) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        File::create(&path).unwrap();
        path
    }

    #[test]
    fn discovers_main_and_subagent_transcripts() {
        let root = std::env::temp_dir().join(format!(
            "cursor-discovery-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::remove_dir_all(&root).ok();

        let main = touch(&root, "my-repo/agent-transcripts/conv-1111/conv-1111.jsonl");
        let sub = touch(
            &root,
            "my-repo/agent-transcripts/conv-1111/subagents/sub-2222.jsonl",
        );
        touch(
            &root,
            "my-repo/agent-transcripts/conv-1111/subagents/._fork.jsonl",
        );
        touch(&root, "my-repo/terminals/1.txt");

        let found = discover(&root);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|t| {
            t.path == main
                && t.session_id == "conv-1111"
                && t.project == "my-repo"
                && !t.is_subagent
                && t.parent_session_id.is_none()
        }));
        assert!(found.iter().any(|t| {
            t.path == sub
                && t.session_id == "sub-2222"
                && t.project == "my-repo"
                && t.is_subagent
                && t.parent_session_id.as_deref() == Some("conv-1111")
        }));

        assert_eq!(
            resolve("conv-1111", &root),
            Some(fs::canonicalize(&main).unwrap())
        );
        assert_eq!(
            resolve("sub-2222", &root),
            Some(fs::canonicalize(&sub).unwrap())
        );
        assert_eq!(resolve("missing", &root), None);
        assert_eq!(subagents_of("conv-1111", &root).len(), 1);
        assert_eq!(subagent_paths(&main), vec![sub.clone()]);
        assert!(is_cursor_subagent_path(&sub));
        assert!(!is_cursor_subagent_path(&main));

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn discovers_cloud_agent_transcripts() {
        let root = std::env::temp_dir().join(format!(
            "cursor-cloud-discovery-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::remove_dir_all(&root).ok();

        let cloud = touch(
            &root,
            "2026-12-02-abc/bc-11111111-2222-3333-4444-555555555555/transcript.json",
        );
        let found = discover_cloud(&root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, cloud);
        assert_eq!(
            found[0].session_id,
            "bc-11111111-2222-3333-4444-555555555555"
        );
        assert_eq!(found[0].project, "2026-12-02-abc");

        fs::remove_dir_all(&root).ok();
    }
}
