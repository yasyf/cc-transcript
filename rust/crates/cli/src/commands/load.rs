use std::path::PathBuf;

use cc_transcript_core::load::{load_json, render_load, scan_path, LoadReport};
use cc_transcript_core::render::display_path;

use crate::output::{CliExit, Out};
use crate::target::{py_path, require_files, resolve_targets, scope_note, warn_unparseable};
use crate::DiscoveryOpts;

pub fn run(paths: &[PathBuf], discovery: &DiscoveryOpts, json: bool) -> Result<(), CliExit> {
    let paths: Vec<PathBuf> = paths
        .iter()
        .map(|p| py_path(&p.to_string_lossy()))
        .collect();
    require_files(
        &paths,
        "'[PATHS]...'",
        "cc-transcript load [OPTIONS] [PATHS]...",
        "cc-transcript load",
    )?;
    let root = discovery.validated_root(
        "cc-transcript load [OPTIONS] [PATHS]...",
        "cc-transcript load",
    )?;
    let targets = resolve_targets(
        &paths,
        &root,
        discovery.project.as_deref(),
        discovery.contains.as_deref(),
        discovery.effective_limit(),
        None,
        None,
    )?;
    let mut report = LoadReport::default();
    let mut skipped = Vec::new();
    for (path, _) in &targets.paths {
        match scan_path(path) {
            Ok(load) => report.merge(load),
            Err(_) => skipped.push(display_path(&path.to_string_lossy())),
        }
    }
    warn_unparseable(&skipped);
    let mut out = Out::new();
    let rendered = if json {
        load_json(&report).dumps()
    } else {
        render_load(&report)
    };
    out.line(&rendered)?;
    if !json {
        if let Some(note) = scope_note(&targets) {
            out.line(&note)?;
        }
    }
    out.finish()
}
