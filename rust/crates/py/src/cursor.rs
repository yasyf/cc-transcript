//! pyo3 exposure of the Cursor transcript surface: IDE discovery, Cloud cache
//! discovery, resolution, and subagent lookup.

use std::path::PathBuf;

use pyo3::prelude::*;

use cc_transcript_core::cursor;

#[pyo3_stub_gen::derive::gen_stub_pyfunction]
#[pyfunction]
#[pyo3(signature = (root=None))]
pub fn cursor_discover(
    root: Option<PathBuf>,
) -> Vec<(PathBuf, String, String, bool, Option<String>)> {
    cursor::discover(&cursor::projects_root(root.as_deref()))
        .into_iter()
        .map(|item| {
            (
                item.path,
                item.session_id,
                item.project,
                item.is_subagent,
                item.parent_session_id,
            )
        })
        .collect()
}

#[pyo3_stub_gen::derive::gen_stub_pyfunction]
#[pyfunction]
#[pyo3(signature = (root=None))]
pub fn cursor_discover_cloud(
    root: Option<PathBuf>,
) -> Vec<(PathBuf, String, String, bool, Option<String>)> {
    cursor::discover_cloud(&cursor::cloud_transcripts_root(root.as_deref()))
        .into_iter()
        .map(|item| {
            (
                item.path,
                item.session_id,
                item.project,
                item.is_subagent,
                item.parent_session_id,
            )
        })
        .collect()
}

#[pyo3_stub_gen::derive::gen_stub_pyfunction]
#[pyfunction]
#[pyo3(signature = (session_id, root=None))]
pub fn cursor_resolve(session_id: &str, root: Option<PathBuf>) -> Option<PathBuf> {
    cursor::resolve(session_id, &cursor::projects_root(root.as_deref()))
}

#[pyo3_stub_gen::derive::gen_stub_pyfunction]
#[pyfunction]
#[pyo3(signature = (session_id, root=None))]
pub fn cursor_subagents_of(
    session_id: &str,
    root: Option<PathBuf>,
) -> Vec<(PathBuf, String, String, bool, Option<String>)> {
    cursor::subagents_of(session_id, &cursor::projects_root(root.as_deref()))
        .into_iter()
        .map(|item| {
            (
                item.path,
                item.session_id,
                item.project,
                item.is_subagent,
                item.parent_session_id,
            )
        })
        .collect()
}

#[pyo3_stub_gen::derive::gen_stub_pyfunction]
#[pyfunction]
pub fn cursor_subagent_paths(path: PathBuf) -> Vec<PathBuf> {
    cursor::subagent_paths(&path)
}

#[pyo3_stub_gen::derive::gen_stub_pyfunction]
#[pyfunction]
pub fn cursor_is_subagent_path(path: PathBuf) -> bool {
    cursor::is_cursor_subagent_path(&path)
}
