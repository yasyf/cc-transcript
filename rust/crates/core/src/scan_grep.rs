use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::ops::Range;

use regex::{Regex, RegexBuilder};
use regex_syntax::hir::literal::{ExtractKind, Extractor};
use regex_syntax::ParserBuilder;

use crate::activity::{result_index, tool_result_metadata};
use crate::filter::event_kind;
use crate::render::{haystack, haystack_bound, tool_haystack, tool_haystack_bound};
use crate::scan::{Budget, ScanBudget, StagingReservation};
use crate::scan_projection::Projected;
use crate::snapshot::{Cancellation, SnapshotError, Status, TranscriptSnapshot};
use crate::snapshot_codec::{encoded_size_bounded, Bound, EventWire};
use crate::toolcall::{expand_tool_names, with_registry, ToolRegistrySnapshot};
use crate::types::{matches_names, ContentBlock, Entry};

pub struct GrepPatternSpec {
    pub id: usize,
    pub pattern: String,
    pub max_matches: Option<usize>,
}

pub struct GrepOptions {
    pub kinds: Vec<String>,
    pub tool: Option<String>,
    pub errors: bool,
    pub where_text: bool,
    pub where_thinking: bool,
    pub where_tools: bool,
    pub context: usize,
    pub with_result: bool,
    pub ignore_case: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GrepHit {
    pub event_index: usize,
    pub pattern_ids: Vec<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrepResultMetadata<'a> {
    pub tool: &'a str,
    pub is_error: bool,
    pub denied: bool,
    pub duration_ms: Option<i64>,
}

pub struct GrepSourceResult<'a, 'store> {
    pub hits: Vec<GrepHit>,
    pub windows: Vec<Range<usize>>,
    pub names: HashMap<&'a str, &'a str>,
    pub results: HashMap<&'a str, GrepResultMetadata<'a>>,
    pub quota_reached: bool,
    pub source_complete: bool,
    staging: StagingReservation<'store>,
    hits_staging: Option<StagingReservation<'store>>,
    windows_staging: Option<StagingReservation<'store>>,
}

struct CompiledPattern {
    id: usize,
    regex: Regex,
    max_matches: Option<usize>,
}

pub struct GrepReducer<'store> {
    patterns: Vec<CompiledPattern>,
    prefilter: Option<regex::bytes::Regex>,
    counts: Vec<usize>,
    options: GrepOptions,
    tool_names: Option<HashSet<String>>,
    registry: std::sync::Arc<ToolRegistrySnapshot>,
    matched_items: usize,
    haystacks_built: usize,
    sources_indexed: usize,
    coverage_complete: bool,
    surveyor: Option<stream::Surveyor>,
    _staging: StagingReservation<'store>,
}

#[derive(Clone, Copy)]
enum Searched<'a> {
    Entry(&'a Entry),
    Projected(&'a Projected),
}

impl Searched<'_> {
    fn kind(self) -> &'static str {
        match self {
            Searched::Entry(event) => event_kind(event),
            Searched::Projected(event) => event.kind(),
        }
    }

    fn haystack_bound(self, options: &GrepOptions, limit: usize) -> Result<usize, SnapshotError> {
        let (text, thinking, tools) = (
            options.where_text,
            options.where_thinking,
            options.where_tools,
        );
        match self {
            Searched::Entry(event) => haystack_bound(event, text, thinking, tools, limit),
            Searched::Projected(event) => event.haystack_bound(text, thinking, tools, limit),
        }
    }

    fn haystack(self, options: &GrepOptions) -> String {
        let (text, thinking, tools) = (
            options.where_text,
            options.where_thinking,
            options.where_tools,
        );
        match self {
            Searched::Entry(event) => haystack(event, text, thinking, tools),
            Searched::Projected(event) => event.haystack(text, thinking, tools),
        }
    }
}

fn incomplete(reason: &str) -> SnapshotError {
    SnapshotError::new(Status::Incomplete, reason)
}

fn invalid(reason: &str) -> SnapshotError {
    SnapshotError::new(Status::InvalidRequest, reason)
}

fn reserve_next<'store, T>(
    items: &mut Vec<T>,
    reservation: &mut Option<StagingReservation<'store>>,
    budget: &mut ScanBudget<'store>,
    cancel: &Cancellation,
) -> Result<(), SnapshotError> {
    if items.len() == items.capacity() {
        let next = items.capacity().max(4).saturating_mul(2);
        let replacement = budget.reserve_staging(next.saturating_mul(size_of::<T>()), cancel)?;
        items.reserve_exact(next - items.len());
        *reservation = Some(replacement);
    }
    Ok(())
}

fn entry_bytes(snapshot: &TranscriptSnapshot, index: usize) -> usize {
    let at = snapshot
        .chunks
        .partition_point(|chunk| chunk.start <= index)
        - 1;
    let chunk = &snapshot.chunks[at];
    let charge = chunk.entry_charges[index - chunk.start];
    charge
        .owned_capacity_bytes
        .saturating_add(charge.opaque_dom_accounted_bytes)
}

fn verbatim(byte: u8, ignore_case: bool) -> bool {
    (byte.is_ascii_alphanumeric() || b"_-.@#$%&*;?!~^|'`()<>".contains(&byte))
        && !(ignore_case && matches!(byte.to_ascii_lowercase(), b'k' | b's'))
}

fn needle(literal: &[u8], ignore_case: bool) -> Option<String> {
    literal
        .split(|byte| !verbatim(*byte, ignore_case))
        .filter(|run| {
            run.iter()
                .any(|byte| byte.is_ascii_alphabetic() && !matches!(byte, b'e' | b'E'))
        })
        .max_by_key(|run| run.len())
        .map(|run| regex::escape(std::str::from_utf8(run).expect("verbatim bytes are ascii")))
}

fn prefilter(
    patterns: &[GrepPatternSpec],
    ignore_case: bool,
    limit: usize,
) -> Option<regex::bytes::Regex> {
    let mut needles = Vec::new();
    for pattern in patterns {
        let hir = ParserBuilder::new()
            .nest_limit(64)
            .build()
            .parse(&pattern.pattern)
            .expect("compiled patterns parse");
        needles.extend(
            [ExtractKind::Prefix, ExtractKind::Suffix]
                .into_iter()
                .find_map(|kind| {
                    Extractor::new()
                        .kind(kind)
                        .extract(&hir)
                        .literals()?
                        .iter()
                        .map(|literal| needle(literal.as_bytes(), ignore_case))
                        .collect::<Option<Vec<_>>>()
                })?,
        );
    }
    regex::bytes::RegexBuilder::new(&needles.join("|"))
        .case_insensitive(ignore_case)
        .size_limit(limit)
        .dfa_size_limit(limit)
        .build()
        .ok()
}

impl<'store> GrepReducer<'store> {
    pub fn new(
        patterns: Vec<GrepPatternSpec>,
        options: GrepOptions,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<Self, SnapshotError> {
        budget.checkpoint(cancel)?;
        if patterns.is_empty() || patterns.len() > 64 {
            return Err(invalid("grep requires between 1 and 64 patterns"));
        }
        let bytes = patterns
            .iter()
            .try_fold(0usize, |total, pattern| {
                total.checked_add(pattern.pattern.len())
            })
            .ok_or_else(|| invalid("pattern byte count overflow"))?;
        if bytes > 65_536 {
            return Err(invalid("grep pattern bytes exceed 65536"));
        }
        for (index, pattern) in patterns.iter().enumerate() {
            if patterns[..index].iter().any(|other| other.id == pattern.id) {
                return Err(invalid("grep pattern ids must be unique"));
            }
        }
        let registry = budget.registry()?;
        let option_bytes = options
            .kinds
            .iter()
            .map(String::len)
            .sum::<usize>()
            .saturating_add(options.tool.as_ref().map_or(0, String::len));
        budget.charge_projection(bytes.saturating_add(option_bytes), 0, cancel)?;
        let mut staging = budget.reserve_staging(
            bytes
                .saturating_add(option_bytes)
                .saturating_mul(32)
                .saturating_add(patterns.len().saturating_mul(256)),
            cancel,
        )?;
        let compiled_budget = (budget.remaining().max_read_bytes / 4).min(1024 * 1024);
        let per_pattern = compiled_budget / patterns.len() / 4;
        if per_pattern < 256 {
            return Err(incomplete("insufficient regex compilation budget"));
        }
        budget.extend_staging(&mut staging, compiled_budget, cancel)?;
        let mut compiled = Vec::with_capacity(patterns.len());
        for pattern in &patterns {
            budget.checkpoint(cancel)?;
            let regex = RegexBuilder::new(&pattern.pattern)
                .case_insensitive(options.ignore_case)
                .size_limit(per_pattern)
                .dfa_size_limit(per_pattern)
                .nest_limit(64)
                .build()
                .map_err(|error| match error {
                    regex::Error::CompiledTooBig(_) => {
                        incomplete("regex compiled size limit exceeded")
                    }
                    _ => SnapshotError::new(Status::InvalidRequest, error.to_string()),
                })?;
            compiled.push(CompiledPattern {
                id: pattern.id,
                regex,
                max_matches: pattern.max_matches.filter(|cap| *cap != 0),
            });
        }
        let prefilter = prefilter(&patterns, options.ignore_case, compiled_budget / 4);
        let tool_names = if let Some(spec) = &options.tool {
            let registry_bytes = registry
                .accounted_allocations()
                .iter()
                .map(|(_, bytes)| *bytes)
                .sum::<usize>();
            budget.extend_staging(
                &mut staging,
                registry_bytes
                    .saturating_add(spec.len())
                    .saturating_mul(8)
                    .saturating_add(8192),
                cancel,
            )?;
            let names = with_registry(registry.clone(), || expand_tool_names(spec));
            budget.charge_projection(names.iter().map(String::len).sum(), 0, cancel)?;
            Some(names)
        } else {
            None
        };
        Ok(Self {
            counts: vec![0; compiled.len()],
            patterns: compiled,
            prefilter,
            options,
            tool_names,
            registry,
            matched_items: 0,
            haystacks_built: 0,
            sources_indexed: 0,
            coverage_complete: true,
            surveyor: None,
            _staging: staging,
        })
    }

    pub fn counts(&self) -> &[usize] {
        &self.counts
    }

    pub fn satisfied(&self) -> bool {
        self.patterns
            .iter()
            .zip(&self.counts)
            .all(|(pattern, count)| pattern.max_matches.is_some_and(|cap| *count >= cap))
    }

    pub fn complete(&self) -> bool {
        self.coverage_complete
    }

    fn mark_skipped_patterns(&mut self) {
        if self
            .patterns
            .iter()
            .zip(&self.counts)
            .any(|(pattern, count)| pattern.max_matches.is_some_and(|cap| *count >= cap))
        {
            self.coverage_complete = false;
        }
    }

    pub fn scan_text(
        &mut self,
        text: &str,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(Vec<usize>, StagingReservation<'store>), SnapshotError> {
        budget.charge_projection(text.len(), 1, cancel)?;
        let mut staging = budget.reserve_staging(
            self.patterns.len().saturating_mul(size_of::<bool>()),
            cancel,
        )?;
        self.mark_skipped_patterns();
        let mut matched = vec![false; self.patterns.len()];
        self.match_text(text, &mut matched, budget, cancel)?;
        let ids = self.commit_matches(&matched, &mut staging, budget, cancel)?;
        Ok((ids, staging))
    }

    fn commit_matches(
        &mut self,
        matched: &[bool],
        staging: &mut StagingReservation<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<Vec<usize>, SnapshotError> {
        let count = matched.iter().filter(|matched| **matched).count();
        if self.matched_items.saturating_add(count) > budget.limits.max_items {
            return Err(budget.exhaust(Budget::Events));
        }
        budget.extend_staging(staging, count.saturating_mul(size_of::<usize>()), cancel)?;
        let mut ids = Vec::with_capacity(count);
        for (index, did_match) in matched.iter().enumerate() {
            if *did_match {
                self.counts[index] += 1;
                ids.push(self.patterns[index].id);
            }
        }
        self.matched_items += count;
        Ok(ids)
    }

    fn tool_matches(&self, name: &str) -> bool {
        self.tool_names
            .as_ref()
            .is_none_or(|names| with_registry(self.registry.clone(), || matches_names(name, names)))
    }

    fn uses_tool(&self, event: Searched<'_>, names: &HashMap<&str, &str>) -> bool {
        let named = |id: &str| names.get(id).is_some_and(|name| self.tool_matches(name));
        match event {
            Searched::Entry(event @ Entry::Assistant(_)) => {
                event.tool_uses().any(|tool| self.tool_matches(&tool.name))
            }
            Searched::Entry(event @ Entry::User(_)) => event
                .tool_results()
                .any(|result| named(result.tool_use_id.as_str())),
            Searched::Projected(event) if event.kind() == "assistant" => {
                event.uses().any(|name| self.tool_matches(name))
            }
            Searched::Projected(event) if event.kind() == "user" => event.results().any(named),
            _ => false,
        }
    }

    pub fn scan_source<'a>(
        &mut self,
        snapshot: &'a TranscriptSnapshot,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<GrepSourceResult<'a, 'store>, SnapshotError> {
        budget.checkpoint(cancel)?;
        if self.satisfied() {
            if snapshot.event_count != 0 {
                self.coverage_complete = false;
            }
            return Ok(GrepSourceResult {
                hits: Vec::new(),
                windows: Vec::new(),
                names: HashMap::new(),
                results: HashMap::new(),
                quota_reached: true,
                source_complete: snapshot.event_count == 0,
                staging: budget.reserve_staging(0, cancel)?,
                hits_staging: None,
                windows_staging: None,
            });
        }
        let mut index_bytes = snapshot.event_count.saturating_mul(size_of::<&Entry>());
        for index in 0..snapshot.event_count {
            budget.charge_projection(0, 1, cancel)?;
            index_bytes = index_bytes
                .saturating_add(snapshot.entry(index).blocks().len().saturating_mul(512));
        }
        let staging = budget.reserve_staging(index_bytes, cancel)?;
        let entries = snapshot.entries();
        for entry in &entries {
            for block in entry.blocks() {
                let bytes = match block {
                    ContentBlock::ToolUse(tool) => tool.id.len().saturating_add(tool.name.len()),
                    ContentBlock::ToolResult(result) => result
                        .tool_use_id
                        .len()
                        .saturating_add(result.denial_kind.as_ref().map_or(0, String::len)),
                    _ => 0,
                };
                budget.charge_projection(bytes.saturating_add(1), 0, cancel)?;
            }
        }
        let joined = result_index(&entries);
        budget.checkpoint(cancel)?;
        let joined: HashMap<_, _> = joined
            .iter()
            .map(|result| (result.tool_use_id, result))
            .collect();
        let mut names = HashMap::new();
        let mut results = HashMap::new();
        for entry in &entries {
            budget.checkpoint(cancel)?;
            for tool in entry.tool_uses() {
                names.insert(tool.id.as_str(), tool.name.as_str());
            }
            if let Entry::Assistant(assistant) = entry {
                for tool in entry.tool_uses() {
                    let result = joined.get(tool.id.as_str());
                    let metadata = tool_result_metadata(
                        assistant.meta.timestamp,
                        result.map(|result| result.block),
                        result.and_then(|result| result.result_ts),
                    );
                    results.insert(
                        tool.id.as_str(),
                        GrepResultMetadata {
                            tool: tool.name.as_str(),
                            is_error: metadata.is_error,
                            denied: metadata.denied,
                            duration_ms: metadata.duration_ms,
                        },
                    );
                }
            }
        }
        self.sources_indexed += 1;
        let mut output = GrepSourceResult {
            hits: Vec::new(),
            windows: Vec::new(),
            names,
            results,
            quota_reached: false,
            source_complete: true,
            staging,
            hits_staging: None,
            windows_staging: None,
        };
        for index in 0..snapshot.event_count {
            let Some((matched, _match_staging)) = self.matches(
                Searched::Entry(snapshot.entry(index)),
                entry_bytes(snapshot, index),
                &output.names,
                &output.results,
                budget,
                cancel,
            )?
            else {
                continue;
            };
            reserve_next(&mut output.hits, &mut output.hits_staging, budget, cancel)?;
            reserve_next(
                &mut output.windows,
                &mut output.windows_staging,
                budget,
                cancel,
            )?;
            let pattern_ids = self.commit_matches(&matched, &mut output.staging, budget, cancel)?;
            output.hits.push(GrepHit {
                event_index: index,
                pattern_ids,
            });
            let range = index.saturating_sub(self.options.context)
                ..index
                    .saturating_add(self.options.context)
                    .saturating_add(1)
                    .min(snapshot.event_count);
            if let Some(last) = output
                .windows
                .last_mut()
                .filter(|last| range.start <= last.end)
            {
                last.end = last.end.max(range.end);
            } else {
                output.windows.push(range);
            }
            if self.satisfied() {
                output.quota_reached = true;
                output.source_complete =
                    index + 1 == snapshot.event_count && self.coverage_complete;
                break;
            }
        }
        output.source_complete &= self.coverage_complete;
        Ok(output)
    }

    pub fn caches(&self) -> bool {
        self.prefilter.is_none() && !self.options.errors && !self.options.with_result
    }

    fn matches(
        &mut self,
        event: Searched<'_>,
        charge: usize,
        names: &HashMap<&str, &str>,
        results: &HashMap<&str, GrepResultMetadata<'_>>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<Option<(Vec<bool>, StagingReservation<'store>)>, SnapshotError> {
        budget.charge_projection(0, 1, cancel)?;
        self.mark_skipped_patterns();
        if !self.options.kinds.is_empty()
            && !self.options.kinds.iter().any(|kind| kind == event.kind())
        {
            return Ok(None);
        }
        if !self.options.errors && self.tool_names.is_some() && !self.uses_tool(event, names) {
            return Ok(None);
        }
        if self.options.errors && !self.options.where_tools {
            return Ok(None);
        }
        let _event_staging = budget.reserve_staging(charge.saturating_mul(4), cancel)?;
        let match_staging = budget.reserve_staging(
            self.patterns.len().saturating_mul(size_of::<bool>()),
            cancel,
        )?;
        let mut matched = vec![false; self.patterns.len()];
        if self.options.errors {
            let Searched::Entry(event) = event else {
                unreachable!("error scans never read projections")
            };
            for block in event.blocks() {
                budget.checkpoint(cancel)?;
                let id = match block {
                    ContentBlock::ToolUse(tool) => tool.id.as_str(),
                    ContentBlock::ToolResult(result) => result.tool_use_id.as_str(),
                    _ => continue,
                };
                if !results
                    .get(id)
                    .is_some_and(|result| result.is_error && self.tool_matches(result.tool))
                {
                    continue;
                }
                let bytes = tool_haystack_bound(block, budget.remaining().max_read_bytes)?;
                let _text_staging = budget.reserve_staging(bytes.saturating_mul(3), cancel)?;
                budget.charge_projection(bytes, 0, cancel)?;
                let text = tool_haystack(block);
                self.haystacks_built += 1;
                self.match_text(&text, &mut matched, budget, cancel)?;
            }
        } else {
            let limit = match event {
                Searched::Entry(_) => budget.remaining().max_read_bytes,
                Searched::Projected(_) => usize::MAX,
            };
            let bytes = event.haystack_bound(&self.options, limit)?;
            let _text_staging = budget.reserve_staging(bytes.saturating_mul(3), cancel)?;
            if let Searched::Entry(_) = event {
                budget.charge_projection(bytes, 0, cancel)?;
            }
            let text = event.haystack(&self.options);
            self.haystacks_built += 1;
            self.match_text(&text, &mut matched, budget, cancel)?;
        }
        Ok(matched
            .iter()
            .any(|matched| *matched)
            .then_some((matched, match_staging)))
    }

    fn match_text(
        &self,
        text: &str,
        matched: &mut [bool],
        budget: &ScanBudget,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        for (index, pattern) in self.patterns.iter().enumerate() {
            budget.checkpoint(cancel)?;
            if matched[index]
                || pattern
                    .max_matches
                    .is_some_and(|cap| self.counts[index] >= cap)
            {
                continue;
            }
            matched[index] = pattern.regex.is_match(text);
        }
        Ok(())
    }
}

impl<'store> GrepSourceResult<'_, 'store> {
    pub fn preflight_render(
        &self,
        snapshot: &TranscriptSnapshot,
        index: usize,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<StagingReservation<'store>, SnapshotError> {
        budget.checkpoint(cancel)?;
        if index >= snapshot.event_count {
            return Err(invalid("render event index is outside snapshot"));
        }
        preflight_render(
            snapshot.entry(index),
            index,
            entry_bytes(snapshot, index),
            snapshot
                .canonical_path
                .as_os_str()
                .len()
                .saturating_add(snapshot.id.len()),
            &self.names,
            budget,
            cancel,
        )
    }

    pub fn emit<E>(
        &self,
        snapshot: &TranscriptSnapshot,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
        mut emit: E,
    ) -> Result<(), SnapshotError>
    where
        E: FnMut(
            GrepEvent<'_>,
            &mut ScanBudget<'store>,
            &Cancellation,
        ) -> Result<(), SnapshotError>,
    {
        for (window_index, window) in self.windows.iter().enumerate() {
            for index in window.clone() {
                emit(
                    GrepEvent {
                        index,
                        entry: snapshot.entry(index),
                        pattern_ids: self
                            .hits
                            .iter()
                            .find(|hit| hit.event_index == index)
                            .map(|hit| hit.pattern_ids.as_slice()),
                        names: &self.names,
                        results: &self.results,
                        generation: &snapshot.id,
                        opens_source: window_index == 0 && index == window.start,
                        opens_window: index == window.start,
                        charge: entry_bytes(snapshot, index),
                        source_bytes: snapshot
                            .canonical_path
                            .as_os_str()
                            .len()
                            .saturating_add(snapshot.id.len()),
                    },
                    budget,
                    cancel,
                )?;
            }
        }
        Ok(())
    }
}

pub struct GrepEvent<'e> {
    pub index: usize,
    pub entry: &'e Entry,
    pub pattern_ids: Option<&'e [usize]>,
    pub names: &'e HashMap<&'e str, &'e str>,
    pub results: &'e HashMap<&'e str, GrepResultMetadata<'e>>,
    pub generation: &'e str,
    pub opens_source: bool,
    pub opens_window: bool,
    charge: usize,
    source_bytes: usize,
}

impl GrepEvent<'_> {
    pub fn preflight_render<'store>(
        &self,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<StagingReservation<'store>, SnapshotError> {
        budget.checkpoint(cancel)?;
        preflight_render(
            self.entry,
            self.index,
            self.charge,
            self.source_bytes,
            self.names,
            budget,
            cancel,
        )
    }
}

fn preflight_render<'store>(
    entry: &Entry,
    index: usize,
    charge: usize,
    source_bytes: usize,
    names: &HashMap<&str, &str>,
    budget: &mut ScanBudget<'store>,
    cancel: &Cancellation,
) -> Result<StagingReservation<'store>, SnapshotError> {
    let mut bytes = charge
        .saturating_mul(16)
        .saturating_add(source_bytes.saturating_mul(8))
        .saturating_add(4096);
    for result in entry.tool_results() {
        bytes = bytes.saturating_add(
            names
                .get(result.tool_use_id.as_str())
                .map_or(0, |name| name.len())
                .saturating_mul(8),
        );
    }
    let staging = budget.reserve_staging(bytes, cancel)?;
    let projected = encoded_size_bounded(
        &EventWire::new(index, entry),
        Bound::budget("event render", budget.remaining().max_read_bytes),
    )
    .map_err(|error| match error.status {
        Status::OutputLimit => budget.exhaust(Budget::ReadBytes),
        _ => error,
    })?;
    budget.charge_projection(projected, 1, cancel)?;
    Ok(staging)
}

#[path = "scan_grep_stream.rs"]
mod stream;

#[cfg(test)]
#[path = "scan_grep_stream_tests.rs"]
mod stream_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::Provider;
    use crate::parse::parse_entry;
    use crate::snapshot::{EntryChunk, SourceIdentity, SourceStamp, WorkLimits};
    use crate::snapshot_activity::ActivityIndex;
    use sonic_rs::{json, Value};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn snapshot(raw: &[Value]) -> TranscriptSnapshot {
        let entries: Vec<_> = raw
            .iter()
            .map(|value| parse_entry(value.clone()).unwrap())
            .collect();
        let activity = ActivityIndex::new(&entries.iter().collect::<Vec<_>>(), None);
        let event_count = entries.len();
        TranscriptSnapshot {
            ledger: crate::snapshot_ledger::LedgerHook::default(),
            id: "generation".into(),
            canonical_path: PathBuf::from("/test.jsonl"),
            stamp: SourceStamp {
                identity: SourceIdentity {
                    device: 1,
                    inode: 1,
                    window_base: 0,
                },
                size: 0,
                mtime_ns: 0,
                ctime_ns: 0,
            },
            provider: Provider::Claude,
            session_id: "s".into(),
            chunks: vec![Arc::new(EntryChunk::new(0, entries))],
            activity: Arc::new(activity),
            window_start: 0,
            committed_bytes: 0,
            provisional_tail: false,
            fence: Vec::new(),
            event_count,
            codex_raw: None,
            codex_append: None,
        }
    }

    fn user(text: &str) -> Value {
        json!({"type":"user","uuid":"u","sessionId":"s","timestamp":"2026-01-01T00:00:00Z","message":{"content":text}})
    }

    fn assistant(blocks: Value) -> Value {
        json!({"type":"assistant","uuid":"a","sessionId":"s","timestamp":"2026-01-01T00:00:00Z","message":{"model":"test","content":blocks}})
    }

    fn tool(id: &str, name: &str, input: Value) -> Value {
        json!({"type":"tool_use","id":id,"name":name,"input":input})
    }

    fn result(id: &str, text: &str, error: bool) -> Value {
        json!({"type":"user","uuid":"r","sessionId":"s","timestamp":"2026-01-01T00:00:00.010500Z","message":{"content":[{"type":"tool_result","tool_use_id":id,"content":text,"is_error":error}]}})
    }

    fn options() -> GrepOptions {
        GrepOptions {
            kinds: vec![],
            tool: None,
            errors: false,
            where_text: true,
            where_thinking: true,
            where_tools: true,
            context: 0,
            with_result: false,
            ignore_case: false,
        }
    }

    fn budget(owner: &crate::snapshot::NativeStore) -> ScanBudget<'_> {
        ScanBudget::new(
            owner,
            WorkLimits {
                max_read_bytes: 8 * 1024 * 1024,
                max_source_read_bytes: 8 * 1024 * 1024,
                max_events: 4096,
                max_items: 4096,
                max_output_bytes: 1024 * 1024,
                max_sources: 100,
                max_discovery_entries: 100,
                deadline_unix_ms: u64::MAX,
            },
        )
    }

    fn reducer<'store>(
        patterns: &[(&str, Option<usize>)],
        options: GrepOptions,
        budget: &mut ScanBudget<'store>,
    ) -> GrepReducer<'store> {
        GrepReducer::new(
            patterns
                .iter()
                .enumerate()
                .map(|(id, (pattern, cap))| GrepPatternSpec {
                    id,
                    pattern: (*pattern).into(),
                    max_matches: *cap,
                })
                .collect(),
            options,
            budget,
            &Cancellation::default(),
        )
        .unwrap()
    }

    #[test]
    fn prefilters_hold_a_verbatim_run_of_every_literal() {
        let filter = |pattern: &str, ignore_case| {
            prefilter(
                &[GrepPatternSpec {
                    id: 0,
                    pattern: pattern.into(),
                    max_matches: None,
                }],
                ignore_case,
                1 << 20,
            )
        };
        let matches = |pattern, ignore_case, line: &str| {
            filter(pattern, ignore_case)
                .unwrap()
                .is_match(line.as_bytes())
        };
        assert!(matches("zoomable", false, r#"{"text":"a zoomable map"}"#));
        assert!(!matches("zoomable", false, r#"{"text":"a zoomed map"}"#));
        assert!(matches(
            "geometric-repack-monorepo",
            true,
            r#"{"command":"git GEOMETRIC-REPACK-MONOREPO"}"#
        ));
        assert!(matches("kelvin", true, r#"{"text":"\u212Aelvin"}"#));
        assert!(matches(
            "caf\\x{e9} said",
            false,
            r#"{"text":"caf\u00e9 said"}"#
        ));
        assert!(matches("C:\\\\temp", false, r#"{"text":"C:\\temp"}"#));
        assert!(matches(
            "src/lib.rs",
            false,
            r#"{"file_path":"src\/lib.rs"}"#
        ));
        for pattern in [r"\d+", "e+", ".*", "foo|", "日本", "1e5"] {
            assert!(filter(pattern, false).is_none(), "{pattern}");
        }
    }

    #[test]
    fn eighteen_patterns_share_one_index_and_one_haystack_per_event() {
        let source = snapshot(&[user("needle"), user("other")]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut grep = reducer(&vec![("needle", None); 18], options(), &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(
            result.hits,
            vec![GrepHit {
                event_index: 0,
                pattern_ids: (0..18).collect()
            }]
        );
        assert_eq!(grep.counts(), &[1; 18]);
        assert_eq!(grep.haystacks_built, 2);
        assert_eq!(grep.sources_indexed, 1);
        assert!(result.source_complete);
    }

    #[test]
    fn overlapping_patterns_have_independent_global_quotas() {
        let source = snapshot(&[user("ab"), user("a"), user("b"), user("tail")]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut grep = reducer(&[("a", Some(1)), ("b", Some(2))], options(), &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(
            result.hits,
            vec![
                GrepHit {
                    event_index: 0,
                    pattern_ids: vec![0, 1]
                },
                GrepHit {
                    event_index: 2,
                    pattern_ids: vec![1]
                }
            ]
        );
        assert_eq!(grep.counts(), &[1, 2]);
        assert!(result.quota_reached);
        assert!(!result.source_complete);
        assert_eq!(grep.haystacks_built, 3);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert!(result.hits.is_empty());
        assert_eq!(grep.sources_indexed, 1);
    }

    #[test]
    fn exact_final_event_quota_is_complete_and_zero_is_unlimited() {
        let source = snapshot(&[user("hit"), user("hit")]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut grep = reducer(&[("hit", Some(2))], options(), &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert!(result.quota_reached && result.source_complete);
        let mut grep = reducer(&[("hit", Some(0))], options(), &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert!(!result.quota_reached && result.source_complete);
        assert_eq!(grep.counts(), &[2]);
    }

    #[test]
    fn later_results_keep_error_denial_and_duration_semantics() {
        let source = snapshot(&[
            assistant(json!([tool("t", "Bash", json!({"command":"oops"}))])),
            result("t", "oops", true),
        ]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut opts = options();
        opts.errors = true;
        opts.tool = Some("Bash".into());
        let mut grep = reducer(&[("oops", Some(1))], opts, &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(result.hits[0].event_index, 0);
        assert_eq!(
            result.results["t"],
            GrepResultMetadata {
                tool: "Bash",
                is_error: true,
                denied: false,
                duration_ms: Some(10)
            }
        );
        assert!(!result.source_complete);
    }

    #[test]
    fn failed_blocks_match_individually_and_count_events_once() {
        let source = snapshot(&[
            assistant(json!([
                tool("a", "Bash", json!({"command":"first"})),
                tool("b", "Bash", json!({"command":"second"}))
            ])),
            result("a", "failed", true),
            result("b", "failed", true),
        ]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut opts = options();
        opts.errors = true;
        opts.kinds = vec!["assistant".into()];
        let mut grep = reducer(
            &[("Bash", None), ("(?s)first.*second", None)],
            opts,
            &mut budget,
        );
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(
            result.hits,
            vec![GrepHit {
                event_index: 0,
                pattern_ids: vec![0]
            }]
        );
        assert_eq!(grep.counts(), &[1, 0]);
        assert_eq!(grep.haystacks_built, 2);
    }

    #[test]
    fn tool_filter_resolves_later_names_and_last_duplicate_result() {
        let source = snapshot(&[
            result("t", "found", true),
            assistant(json!([tool("t", "Bash", json!({}))])),
            result("t", "success", false),
        ]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut opts = options();
        opts.tool = Some("Bash".into());
        let mut grep = reducer(&[("found", None)], opts, &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(result.hits[0].event_index, 0);
        assert!(!result.results["t"].is_error);
        assert_eq!(result.names["t"], "Bash");
    }

    #[test]
    fn context_windows_merge_and_case_flags_hold() {
        let source = snapshot(&[
            user("before"),
            user("HIT"),
            user("middle"),
            user("hit"),
            user("after"),
            user("tail"),
        ]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut opts = options();
        opts.context = 1;
        opts.ignore_case = true;
        let mut grep = reducer(&[("hit", None)], opts, &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(result.windows, vec![0..5]);
        assert_eq!(grep.counts(), &[2]);
    }

    #[test]
    fn oversized_event_is_rejected_before_haystack_production() {
        let source = snapshot(&[user(&"x".repeat(32768)), user("never")]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut grep = reducer(&[("x", None)], options(), &mut budget);
        budget.limits.max_read_bytes = budget.progress.projection_bytes + 8192;
        let error = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .err()
            .unwrap();
        assert_eq!(error.status, Status::Incomplete);
        assert_eq!(grep.haystacks_built, 0);
        assert_eq!(grep.counts(), &[0]);
    }

    #[test]
    fn context_render_leaves_the_output_cap_to_the_rendered_line() {
        let source = snapshot(&[user("hit"), user(&"x".repeat(32768))]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut opts = options();
        opts.context = 1;
        let mut grep = reducer(&[("hit", Some(1))], opts, &mut budget);
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        budget.limits.max_output_bytes = 1024;
        let output = budget.progress.output_bytes;
        let _staging = result
            .preflight_render(&source, 1, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(budget.progress.output_bytes, output);
        assert_eq!(
            budget
                .charge_output(1025, &Cancellation::default())
                .unwrap_err()
                .status,
            Status::OutputLimit
        );
    }

    #[test]
    fn cancelled_and_expired_scans_do_not_visit_source_or_producer() {
        let source = snapshot(&[user("hit")]);
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut grep = reducer(&[("hit", None)], options(), &mut budget);
        let cancel = Cancellation::default();
        cancel.cancel();
        assert_eq!(
            grep.scan_source(&source, &mut budget, &cancel)
                .err()
                .unwrap()
                .status,
            Status::Cancelled
        );
        budget.limits.deadline_unix_ms = 0;
        assert_eq!(
            grep.scan_source(&source, &mut budget, &Cancellation::default())
                .err()
                .unwrap()
                .status,
            Status::Deadline
        );
        assert_eq!((grep.sources_indexed, grep.haystacks_built), (0, 0));
    }

    #[test]
    fn pattern_limits_and_duplicate_ids_fail_before_compile() {
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let patterns = vec![
            GrepPatternSpec {
                id: 7,
                pattern: "a".into(),
                max_matches: None,
            },
            GrepPatternSpec {
                id: 7,
                pattern: "b".into(),
                max_matches: None,
            },
        ];
        assert_eq!(
            GrepReducer::new(patterns, options(), &mut budget, &Cancellation::default())
                .err()
                .unwrap()
                .status,
            Status::InvalidRequest
        );
        assert_eq!(budget.progress.projection_bytes, 0);
        budget.limits.max_read_bytes = 16;
        assert_eq!(
            GrepReducer::new(
                vec![GrepPatternSpec {
                    id: 0,
                    pattern: "a".into(),
                    max_matches: None
                }],
                options(),
                &mut budget,
                &Cancellation::default()
            )
            .err()
            .unwrap()
            .status,
            Status::Incomplete
        );
    }

    #[test]
    fn bounded_haystack_sizes_match_existing_renderers_for_all_masks() {
        let source = snapshot(&[
            user("a\n\t\"é"),
            assistant(
                json!([{"type":"text","text":""},{"type":"text","text":"a"},{"type":"thinking","thinking":"thought"},tool("t","Bash",json!({"command":"echo \"é\"","nested":[true,null,1.25,-0.0]}))]),
            ),
            result("t", "result", true),
        ]);
        for index in 0..source.event_count {
            for mask in 0..8 {
                let flags = (mask & 1 != 0, mask & 2 != 0, mask & 4 != 0);
                let actual = haystack(source.entry(index), flags.0, flags.1, flags.2);
                let bound =
                    haystack_bound(source.entry(index), flags.0, flags.1, flags.2, usize::MAX)
                        .unwrap();
                assert_eq!(bound, actual.len(), "event {index}, mask {mask}");
                if bound > 0 {
                    assert!(haystack_bound(
                        source.entry(index),
                        flags.0,
                        flags.1,
                        flags.2,
                        bound - 1
                    )
                    .is_err());
                }
            }
        }
    }

    #[test]
    fn repeated_small_sources_reuse_staging_without_consuming_byte_work() {
        let source = snapshot(&(0..100).map(|_| user("none")).collect::<Vec<_>>());
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        let mut grep = reducer(&[("absent", None)], options(), &mut budget);
        budget.limits.max_read_bytes = 20_000;
        budget.limits.max_events = 10_000;
        let before = budget.progress.projection_bytes;
        let first = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert!(first.hits.is_empty());
        let per_source = budget.progress.projection_bytes - before;
        assert!(per_source > 0);
        let peak = budget.progress.staging_peak_reserved_bytes;
        drop(first);
        for _ in 1..32 {
            let result = grep
                .scan_source(&source, &mut budget, &Cancellation::default())
                .unwrap();
            assert!(result.hits.is_empty());
            drop(result);
        }
        assert_eq!(budget.progress.projection_bytes - before, per_source * 32);
        assert_eq!(budget.progress.staging_peak_reserved_bytes, peak);
        assert!(budget.progress.projection_bytes < budget.limits.max_read_bytes);
    }
    #[test]
    fn many_growing_matches_amortize_global_staging_admissions() {
        let source = snapshot(
            &(1..=512)
                .map(|size| user(&"x".repeat(size)))
                .collect::<Vec<_>>(),
        );
        let owner = crate::snapshot::NativeStore::new(&json!({})).unwrap();
        let mut budget = budget(&owner);
        budget.limits.max_read_bytes = 4 * 1024 * 1024;
        budget.limits.max_events = 8192;
        let mut grep = reducer(&[("x", None)], options(), &mut budget);
        let before = budget.progress.staging_admissions;
        let result = grep
            .scan_source(&source, &mut budget, &Cancellation::default())
            .unwrap();
        assert_eq!(result.hits.len(), 512);
        assert!(budget.progress.staging_admissions - before <= 12);
        assert!(
            budget.progress.staging_peak_live_bytes <= budget.progress.staging_peak_reserved_bytes
        );
    }
}
