use std::collections::{HashMap, VecDeque};
use std::fs::{File, Metadata};
use std::io::Read;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use memchr::memmem;
use sonic_rs::{json, JsonValueTrait};

use super::{incomplete, GrepEvent, GrepReducer, GrepResultMetadata, Searched};
use crate::activity::tool_result_metadata;
use crate::gateway::{sniff_provider, Provider};
use crate::scan::{ScanBudget, ScanControl, StagingReservation};
use crate::scan_checkpoint::{
    digest, FileLayer, GrepCheckpoints, Prefix, QueryLayer, Queued, ReducerState, Replayed,
    SourceRecord, Span, PREFIX_SEGMENT,
};
use crate::scan_index::{needs, Builder, IndexReader, Need, Opened};
use crate::scan_projection::Projected;
use crate::scan_stream::{LineSpan, SourceStream};
use crate::snapshot::{now_ms, Cancellation, SnapshotError, SourceStamp, Status};
use crate::snapshot_memory::entry_charge;
use crate::types::{ContentBlock, Entry};

const SURVEY_THREADS: usize = 8;
const SURVEY_AHEAD: usize = 4 * SURVEY_THREADS;
const SURVEY_BLOCK: usize = 1024 * 1024;
const SURVEY_LINE: usize = 64 * 1024 * 1024;
const FENCE_BYTES: usize = 64;

struct Survey {
    stamp: SourceStamp,
    events: usize,
}

#[derive(Default)]
struct SurveyQueue {
    next: usize,
    consumed: usize,
    done: HashMap<usize, Option<Survey>>,
}

#[derive(Default)]
struct Surveys {
    queue: Mutex<SurveyQueue>,
    ready: Condvar,
    stopped: AtomicBool,
}

pub(super) struct Surveyor {
    order: HashMap<PathBuf, usize>,
    shared: Arc<Surveys>,
    workers: Vec<JoinHandle<()>>,
}

impl Surveyor {
    fn start(paths: Vec<PathBuf>, prefilter: &regex::bytes::Regex, deadline_unix_ms: u64) -> Self {
        let mut order = HashMap::new();
        for (index, path) in paths.iter().enumerate() {
            order.entry(path.clone()).or_insert(index);
        }
        let paths: Arc<[PathBuf]> = paths.into();
        let shared = Arc::new(Surveys::default());
        let workers = (0..SURVEY_THREADS.min(paths.len()))
            .map(|_| {
                let (paths, shared, prefilter) = (paths.clone(), shared.clone(), prefilter.clone());
                std::thread::spawn(move || {
                    let mut queue = shared.queue.lock().expect("survey queue");
                    while !shared.stopped.load(Ordering::Acquire) && queue.next < paths.len() {
                        if queue.next > queue.consumed + SURVEY_AHEAD {
                            queue = shared.ready.wait(queue).expect("survey queue");
                            continue;
                        }
                        let index = queue.next;
                        queue.next += 1;
                        drop(queue);
                        let outcome =
                            survey(&paths[index], &prefilter, deadline_unix_ms, &shared.stopped);
                        queue = shared.queue.lock().expect("survey queue");
                        queue.done.insert(index, outcome);
                        shared.ready.notify_all();
                    }
                })
            })
            .collect();
        Self {
            order,
            shared,
            workers,
        }
    }

    fn take(&mut self, path: &Path) -> Option<Survey> {
        let index = self.order.remove(path)?;
        let mut queue = self.shared.queue.lock().expect("survey queue");
        queue.consumed = queue.consumed.max(index);
        self.shared.ready.notify_all();
        loop {
            if let Some(outcome) = queue.done.remove(&index) {
                return outcome;
            }
            queue = self.shared.ready.wait(queue).expect("survey queue");
        }
    }
}

impl Drop for Surveyor {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        drop(self.shared.queue.lock().expect("survey queue"));
        self.shared.ready.notify_all();
        for worker in self.workers.drain(..) {
            worker.join().expect("survey worker");
        }
    }
}

struct ToolName {
    name: String,
    referenced: bool,
}

struct StreamSlot<'store> {
    index: usize,
    line: Option<(LineSpan, u64)>,
    span: Option<LineSpan>,
    entry: Option<Entry>,
    projected: Option<Projected>,
    charge: usize,
    pattern_ids: Option<Vec<usize>>,
    staging: StagingReservation<'store>,
}

enum Validity {
    Valid,
    Invalid,
    Unverified,
}

enum Join {
    Settled,
    Open,
    Unloaded(usize),
}

struct GrepStream<'store> {
    query_key: Option<String>,
    size: u64,
    revision: String,
    generation: String,
    source_bytes: usize,
    render_names: bool,
    names: HashMap<String, ToolName>,
    staging: StagingReservation<'store>,
    queue: VecDeque<StreamSlot<'store>>,
    history: Vec<Replayed>,
    parsed: usize,
    decided: usize,
    emitted: usize,
    last_emitted: Option<usize>,
    last_hit: Option<usize>,
    stopped: Option<usize>,
    committed: u64,
    fence: Vec<u8>,
    sniffed: bool,
    names_base: u64,
    names_final: bool,
    capture: Option<(FileLayer, QueryLayer)>,
    poisoned: bool,
    index: Option<IndexReader>,
    feeding: bool,
    builder: Option<Builder<'store>>,
    prefix: Prefix,
    proof: Option<Prefix>,
    frozen: bool,
    tail: Option<(LineSpan, u64)>,
    raw: bool,
}

impl StreamSlot<'_> {
    fn is_user(&self) -> bool {
        match (&self.entry, &self.projected) {
            (Some(entry), _) => matches!(entry, Entry::User(_)),
            (None, Some(projected)) => projected.kind() == "user",
            (None, None) => false,
        }
    }

    fn results(&self) -> Vec<&str> {
        match (&self.entry, &self.projected) {
            (Some(entry), _) => entry
                .tool_results()
                .map(|result| result.tool_use_id.as_str())
                .collect(),
            (None, Some(projected)) => projected.results().collect(),
            (None, None) => Vec::new(),
        }
    }
}

fn unresolved(names: &HashMap<String, ToolName>, ids: &[&str]) -> bool {
    ids.iter().any(|id| !names.contains_key(*id))
}

fn resolve<'n>(
    names: &'n mut HashMap<String, ToolName>,
    ids: &[&str],
    mark: bool,
) -> HashMap<&'n str, &'n str> {
    if mark {
        for id in ids {
            if let Some(slot) = names.get_mut(*id) {
                slot.referenced = true;
            }
        }
    }
    let names: &'n HashMap<String, ToolName> = names;
    ids.iter()
        .filter_map(|id| {
            names
                .get_key_value(*id)
                .map(|(id, slot)| (id.as_str(), slot.name.as_str()))
        })
        .collect()
}

fn joined<'q>(
    queue: &'q VecDeque<StreamSlot<'_>>,
    position: usize,
) -> (HashMap<&'q str, GrepResultMetadata<'q>>, Join) {
    let Some(entry @ Entry::Assistant(assistant)) = queue[position].entry.as_ref() else {
        return (HashMap::new(), Join::Settled);
    };
    let uses: Vec<_> = entry.tool_uses().collect();
    let mut found = HashMap::new();
    let mut join = Join::Open;
    for (at, later) in queue.iter().enumerate().skip(position + 1) {
        if found.len() == uses.len() {
            break;
        }
        match &later.entry {
            None => {
                join = Join::Unloaded(at);
                break;
            }
            Some(Entry::Assistant(next))
                if next.request_id.is_none() || next.request_id != assistant.request_id =>
            {
                join = Join::Settled;
                break;
            }
            Some(Entry::User(user)) => {
                for block in user.tool_results() {
                    if uses.iter().any(|tool| tool.id == block.tool_use_id) {
                        found
                            .entry(block.tool_use_id.as_str())
                            .or_insert((block, user.meta.timestamp));
                    }
                }
            }
            Some(_) => {}
        }
    }
    if found.len() == uses.len() {
        join = Join::Settled;
    }
    let results = uses
        .into_iter()
        .map(|tool| {
            let result = found.get(tool.id.as_str());
            let metadata = tool_result_metadata(
                assistant.meta.timestamp,
                result.map(|(block, _)| *block),
                result.map(|(_, at)| *at),
            );
            (
                tool.id.as_str(),
                GrepResultMetadata {
                    tool: tool.name.as_str(),
                    is_error: metadata.is_error,
                    denied: metadata.denied,
                    duration_ms: metadata.duration_ms,
                },
            )
        })
        .collect();
    (results, join)
}

fn parse(
    bytes: &[u8],
    budget: &mut ScanBudget<'_>,
    cancel: &Cancellation,
) -> Result<Option<Entry>, SnapshotError> {
    budget.charge_parse(cancel)?;
    let mut entries = Vec::with_capacity(1);
    crate::parse::parse_line(bytes, &mut entries, &|_| true)
        .map_err(|error| SnapshotError::new(Status::ParseError, format!("{error:?}")))?;
    Ok(entries.pop())
}

fn revision(stamp: &SourceStamp) -> String {
    format!("{}:{}:{}", stamp.size, stamp.mtime_ns, stamp.ctime_ns)
}

fn span(line: LineSpan, digest: u64) -> Span {
    Span {
        offset: line.offset,
        len: line.len,
        terminated: line.terminated,
        digest,
    }
}

fn charge_of(entry: &Entry) -> usize {
    let charge = entry_charge(entry);
    charge
        .owned_capacity_bytes
        .saturating_add(charge.opaque_dom_accounted_bytes)
}

fn json_space(byte: &u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

fn object_line(bytes: &[u8]) -> bool {
    let start = bytes.iter().take_while(|byte| json_space(byte)).count();
    bytes.get(start) == Some(&b'{')
        && sonic_rs::get_from_slice(bytes, &[] as &[&str]).is_ok_and(|value| {
            bytes[start + value.as_raw_str().len()..]
                .iter()
                .all(json_space)
        })
}

fn joined_results(bytes: &[u8]) -> bool {
    memmem::find(bytes, b"\"tool_result\"").is_some()
        && memmem::find_iter(bytes, b"\"text\"").nth(3).is_some()
}

fn declared_tools(bytes: &[u8]) -> Vec<(String, String)> {
    let assistant = sonic_rs::get_from_slice(bytes, &["type"])
        .is_ok_and(|kind| kind.as_str() == Some("assistant"));
    let Some(content) = assistant
        .then(|| sonic_rs::get_from_slice(bytes, &["message", "content"]).ok())
        .flatten()
    else {
        return Vec::new();
    };
    sonic_rs::to_array_iter(content.as_raw_str())
        .flatten()
        .filter_map(|block| {
            let block = block.as_raw_str();
            let field = |key: &str| sonic_rs::get_from_str(block, &[key]).ok();
            (field("type")?.as_str()? == "tool_use").then_some(())?;
            Some((
                field("id")?.as_str()?.to_owned(),
                field("name")?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn survey(
    path: &Path,
    prefilter: &regex::bytes::Regex,
    deadline_unix_ms: u64,
    stopped: &AtomicBool,
) -> Option<Survey> {
    let mut file = File::open(path).ok()?;
    let stamp = SourceStamp::of(&file.metadata().ok().filter(Metadata::is_file)?);
    let mut unread = stamp.size;
    let mut buffer = Vec::with_capacity(SURVEY_BLOCK);
    let mut scanned = 0;
    let mut sniffed = false;
    let mut events = 0;
    loop {
        if stopped.load(Ordering::Acquire) || now_ms() >= deadline_unix_ms {
            return None;
        }
        let mut start = 0;
        while let Some(at) = memchr::memchr(b'\n', &buffer[scanned..]) {
            let line = &buffer[start..scanned + at];
            if !sniffed && !line.iter().all(u8::is_ascii_whitespace) {
                sniffed = true;
                if sniff_provider(line) != Provider::Claude {
                    return None;
                }
            }
            if prefilter.is_match(line) || joined_results(line) {
                return None;
            }
            events += usize::from(object_line(line));
            start = scanned + at + 1;
            scanned = start;
        }
        buffer.drain(..start);
        scanned = buffer.len();
        if unread == 0 {
            return buffer.is_empty().then_some(Survey { stamp, events });
        }
        if buffer.len() > SURVEY_LINE {
            return None;
        }
        let count = SURVEY_BLOCK.min(unread as usize);
        let filled = buffer.len();
        buffer.resize(filled + count, 0);
        file.read_exact(&mut buffer[filled..]).ok()?;
        unread -= count as u64;
    }
}

fn saves(error: &SnapshotError) -> bool {
    matches!(
        error.status,
        Status::Incomplete
            | Status::OutputLimit
            | Status::RetainedLimit
            | Status::Deadline
            | Status::Cancelled
    )
}

impl<'store> GrepReducer<'store> {
    fn state(&self) -> ReducerState {
        ReducerState {
            counts: self.counts.clone(),
            matched_items: self.matched_items,
            coverage_complete: self.coverage_complete,
        }
    }

    /// Reads `paths` ahead of the scan on parallel threads, in the order the
    /// scan visits them, and marks each one whose every line the prefilter
    /// rules out, so `scan_stream` counts its events without reading it again.
    /// A path that changes before its turn is scanned as usual.
    pub fn survey(&mut self, paths: Vec<PathBuf>, deadline_unix_ms: u64) {
        if let Some(prefilter) = self.prefilter.as_ref().filter(|_| paths.len() > 1) {
            self.surveyor = Some(Surveyor::start(paths, prefilter, deadline_unix_ms));
        }
    }

    fn candidate(&self, bytes: &[u8]) -> bool {
        self.prefilter
            .as_ref()
            .is_none_or(|prefilter| prefilter.is_match(bytes))
            || joined_results(bytes)
    }

    fn needs(&self) -> Vec<[Need; 2]> {
        self.patterns
            .iter()
            .zip(&self.counts)
            .filter(|(pattern, count)| pattern.max_matches.is_none_or(|cap| **count < cap))
            .map(|(pattern, _)| needs(pattern.regex.as_str(), self.options.ignore_case))
            .collect()
    }

    fn keys(
        &self,
        store: &GrepCheckpoints,
        path: &Path,
        source: &SourceStream<'_>,
        render_names: bool,
    ) -> Result<(String, String), SnapshotError> {
        let canonical = std::fs::canonicalize(path)
            .map_err(|error| SnapshotError::new(Status::Incomplete, error.to_string()))?;
        let file = store
            .key(json!({
                "schema": crate::snapshot::SCHEMA,
                "classifier": {"id": "native", "version": "1"},
                "path": canonical.to_string_lossy().as_ref(),
                "device": source.stamp.identity.device.to_string(),
                "inode": source.stamp.identity.inode.to_string(),
            }))
            .map_err(|error| SnapshotError::new(Status::InvalidRequest, error))?;
        let query = store
            .key(json!({
                "file": file,
                "registry": self.registry.fingerprint(),
                "patterns": self.patterns.iter().map(|pattern| json!([pattern.id.to_string(), pattern.regex.as_str(), pattern.max_matches.map(|cap| cap.to_string())])).collect::<Vec<_>>(),
                "options": {
                    "kinds": self.options.kinds,
                    "tool": self.options.tool,
                    "ignore_case": self.options.ignore_case,
                    "where": [self.options.where_text, self.options.where_thinking, self.options.where_tools],
                    "context": self.options.context.to_string(),
                },
                "render_names": render_names,
                "start": sonic_rs::to_string(&self.state()).expect("reducer state is json"),
            }))
            .map_err(|error| SnapshotError::new(Status::InvalidRequest, error))?;
        Ok((file, query))
    }

    pub fn scan_stream<E>(
        &mut self,
        path: &Path,
        render_names: bool,
        checkpoints: Option<&GrepCheckpoints>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
        mut emit: E,
    ) -> Result<Option<ScanControl>, SnapshotError>
    where
        E: FnMut(
            GrepEvent<'_>,
            &mut ScanBudget<'store>,
            &Cancellation,
        ) -> Result<(), SnapshotError>,
    {
        let mut source = SourceStream::open(path, 0, budget, cancel)?;
        if let Some(clean) = self
            .surveyor
            .as_mut()
            .and_then(|surveyor| surveyor.take(path))
            .filter(|clean| checkpoints.is_none() && clean.stamp == source.stamp)
        {
            let remaining = budget.remaining();
            if clean.stamp.size <= remaining.max_source_read_bytes as u64
                && clean.events <= remaining.max_events
            {
                budget.charge_source(clean.stamp.size as usize)?;
                budget.charge_projection(0, clean.events, cancel)?;
                budget.progress.surveyed_sources += 1;
                return Ok(Some(ScanControl::Continue));
            }
        }
        let generation = source.generation();
        let keys = checkpoints
            .map(|store| self.keys(store, path, &source, render_names))
            .transpose()?;
        let mut stream = GrepStream {
            query_key: keys.as_ref().map(|(_, query)| query.clone()),
            size: source.stamp.size,
            revision: revision(&source.stamp),
            source_bytes: path.as_os_str().len().saturating_add(generation.len()),
            generation,
            render_names,
            names: HashMap::new(),
            staging: budget.reserve_staging(0, cancel)?,
            queue: VecDeque::new(),
            history: Vec::new(),
            parsed: 0,
            decided: 0,
            emitted: 0,
            last_emitted: None,
            last_hit: None,
            stopped: None,
            committed: 0,
            fence: Vec::new(),
            sniffed: false,
            names_base: 0,
            names_final: false,
            capture: None,
            poisoned: false,
            index: None,
            feeding: false,
            builder: None,
            prefix: Prefix::new(checkpoints.map_or(PREFIX_SEGMENT, GrepCheckpoints::segment)),
            proof: None,
            frozen: false,
            tail: None,
            raw: checkpoints.is_none() && self.prefilter.is_some(),
        };
        let build_lock = match (checkpoints, &keys) {
            (Some(store), Some((file_key, _))) if store.indexes(stream.size) => {
                store.build_lock(file_key)
            }
            _ => None,
        };
        let mut basis = None;
        if let (Some(store), Some((file_key, query_key))) = (checkpoints, &keys) {
            let (loaded, bytes) = store.load(file_key, budget.remaining().max_read_bytes);
            budget.charge_projection(bytes, 0, cancel)?;
            if let Some(loaded) = loaded {
                let record = &loaded.record;
                let mut validity = stream.validates(record, &mut source, budget, cancel)?;
                let saved = record
                    .queries
                    .iter()
                    .find(|layer| {
                        &layer.key == query_key && layer.committed <= record.file.committed
                    })
                    .cloned();
                if let Some(layer) = record.file.index.clone().filter(|index| {
                    matches!(validity, Validity::Valid)
                        && index.committed <= record.file.committed
                        && saved.as_ref().is_none_or(|layer| {
                            layer.indexed
                                || layer.queue.iter().any(|queued| queued.span.is_none())
                                || layer.stopped.is_none() && layer.parsed < index.events
                        })
                }) {
                    match IndexReader::open(
                        &store.index_dir(file_key),
                        layer,
                        &self.needs(),
                        budget,
                        cancel,
                    )? {
                        Opened::Ready(reader) => {
                            budget.progress.cache_hits += 1;
                            stream.index = Some(reader);
                        }
                        Opened::Missing => {}
                        Opened::Damaged => {
                            store.discard_index(file_key);
                            budget.progress.cache_invalidations += 1;
                        }
                    }
                }
                let layer = saved.filter(|layer| {
                    !layer.indexed && layer.queue.iter().all(|queued| queued.span.is_some())
                        || stream
                            .index
                            .as_ref()
                            .is_some_and(|reader| layer.parsed <= reader.layer.events)
                });
                if let Validity::Valid = validity {
                    validity = match layer {
                        Some(layer) => {
                            let restored = self.restore(
                                &mut stream,
                                &mut source,
                                &record.file,
                                layer,
                                budget,
                                cancel,
                                &mut emit,
                            );
                            if stream.poisoned {
                                store.discard(file_key);
                            }
                            if restored? {
                                Validity::Valid
                            } else {
                                Validity::Invalid
                            }
                        }
                        None if record.file.committed == stream.size || stream.index.is_some() => {
                            stream.adopt(&record.file, budget, cancel)?;
                            Validity::Valid
                        }
                        None => Validity::Valid,
                    };
                }
                match validity {
                    Validity::Valid => basis = Some(loaded),
                    Validity::Invalid => {
                        store.discard(file_key);
                        stream.index = None;
                        budget.progress.cache_invalidations += 1;
                    }
                    Validity::Unverified => store.discard(file_key),
                }
            }
        }
        if let (Some(_), Some(store), Some((file_key, _))) = (&build_lock, checkpoints, &keys) {
            let start = match &stream.index {
                Some(reader) if stream.parsed <= reader.layer.events => Some(Some(&reader.layer)),
                Some(_) => None,
                None => (stream.parsed == 0).then_some(None),
            };
            if let Some(layer) = start {
                stream.builder = Builder::start(
                    &store.index_dir(file_key),
                    layer,
                    stream.size,
                    budget,
                    cancel,
                )?;
            }
        }
        let result = self.drive(&mut stream, &mut source, budget, cancel, &mut emit);
        let damaged = stream.index.as_ref().is_some_and(IndexReader::is_damaged)
            || stream.builder.as_ref().is_some_and(Builder::is_damaged);
        if let (Some(store), Some((file_key, _))) = (checkpoints, &keys) {
            if damaged {
                store.discard_index(file_key);
                budget.progress.cache_invalidations += 1;
            }
            if !stream.poisoned && result.as_ref().map_or_else(saves, Option::is_some) {
                if let Some((mut file, query)) =
                    stream.capture.take().or_else(|| stream.capture(self))
                {
                    let published = match (&mut stream.builder, damaged) {
                        (Some(builder), false) => builder.publish().ok(),
                        _ => None,
                    };
                    let builds = published.is_some();
                    file.index = published;
                    let saved = store.save(
                        SourceRecord {
                            key: file_key.clone(),
                            size: stream.size,
                            revision: stream.revision.clone(),
                            file,
                            queries: vec![query],
                        },
                        builds,
                        basis.as_ref(),
                        budget.remaining().max_read_bytes,
                    );
                    if let Ok(saved) = saved {
                        budget.progress.projection_bytes += saved.read;
                        if let (Some(builder), true, true) =
                            (&mut stream.builder, builds, saved.published)
                        {
                            builder.retire();
                        }
                    }
                }
            }
            if stream.poisoned {
                store.discard(file_key);
            }
        }
        drop(build_lock);
        let Some(eof) = result? else {
            return Ok(None);
        };
        if let Some(grown) = source.verify()? {
            stream.reverify(grown, &mut source, budget, cancel)?;
        }
        let names_used = stream.names.values().any(|slot| slot.referenced);
        Ok(Some(match stream.stopped {
            Some(hit) => ScanControl::Stop {
                source_complete: eof && stream.parsed == hit + 1 && self.coverage_complete,
                names_through: (names_used && !eof && !stream.names_final)
                    .then(|| stream.committed.max(stream.names_base)),
            },
            None => ScanControl::Continue,
        }))
    }

    fn drive<E>(
        &mut self,
        stream: &mut GrepStream<'store>,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
        emit: &mut E,
    ) -> Result<Option<bool>, SnapshotError>
    where
        E: FnMut(
            GrepEvent<'_>,
            &mut ScanBudget<'store>,
            &Cancellation,
        ) -> Result<(), SnapshotError>,
    {
        stream.decide(self, false, source, budget, cancel)?;
        stream.emit(self, false, source, budget, cancel, emit)?;
        stream.feed(self, source, budget, cancel, emit)?;
        while !stream.finished(self.options.context) {
            let Some(line) = source.next_line(budget, cancel)? else {
                if stream.capture.is_none() {
                    stream.capture = stream.capture(self);
                }
                stream.decide(self, true, source, budget, cancel)?;
                stream.emit(self, true, source, budget, cancel, emit)?;
                return Ok(Some(true));
            };
            if !line.terminated {
                stream.capture = stream.capture(self);
            }
            let bytes = source.bytes(&line);
            if !stream.sniffed && !bytes.iter().all(u8::is_ascii_whitespace) {
                stream.sniffed = true;
                if sniff_provider(bytes) != Provider::Claude {
                    stream.builder = None;
                    return Ok(None);
                }
            }
            if stream.raw && line.terminated && !self.candidate(bytes) {
                let names = stream.render_names || self.tool_names.is_some();
                stream.skip(line, bytes, names, budget, cancel)?;
            } else {
                let sum = digest(bytes);
                if !line.terminated {
                    stream.tail = Some((line, sum));
                }
                if let Some(entry) = parse(bytes, budget, cancel)? {
                    let projected = match (&mut stream.builder, line.terminated) {
                        (Some(builder), true) => builder.add(line, sum, &entry, budget, cancel)?,
                        _ => None,
                    };
                    stream.push(line, sum, entry, projected, budget, cancel)?;
                }
            }
            if line.terminated {
                stream.commit(line, source, budget, cancel)?;
            }
            stream.decide(self, false, source, budget, cancel)?;
            stream.emit(self, false, source, budget, cancel, emit)?;
        }
        Ok(Some(false))
    }

    fn restore<E>(
        &mut self,
        stream: &mut GrepStream<'store>,
        source: &mut SourceStream<'store>,
        file: &FileLayer,
        layer: QueryLayer,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
        emit: &mut E,
    ) -> Result<bool, SnapshotError>
    where
        E: FnMut(
            GrepEvent<'_>,
            &mut ScanBudget<'store>,
            &Cancellation,
        ) -> Result<(), SnapshotError>,
    {
        let limit = stream.index.as_ref().map_or(layer.committed, |reader| {
            reader.layer.committed.max(layer.committed)
        });
        let mut spans = Vec::with_capacity(layer.queue.len());
        for queued in &layer.queue {
            spans.push(match queued.span {
                Some(span) => span,
                None => {
                    let (line, sum) = stream
                        .index
                        .as_ref()
                        .expect("span-less layers restore through an index")
                        .row(queued.index, budget, cancel)?;
                    span(line, sum)
                }
            });
        }
        let mut lines = Vec::with_capacity(layer.queue.len() + layer.replay.len());
        for span in spans
            .iter()
            .copied()
            .chain(layer.replay.iter().map(|replayed| replayed.span))
        {
            if span.offset + span.len as u64 > limit {
                return Ok(false);
            }
            let bytes = source.read_span(&span.into(), budget, cancel)?;
            if digest(&bytes) != span.digest {
                return Ok(false);
            }
            lines.push(bytes);
        }
        budget.progress.cache_hits += 1;
        budget.extend_staging(
            &mut stream.staging,
            layer.replay.len() * size_of::<Replayed>(),
            cancel,
        )?;
        stream.adopt(file, budget, cancel)?;
        for (id, used) in &layer.referenced {
            match stream.names.get_mut(id) {
                Some(slot) if slot.name == *used => slot.referenced = true,
                _ => {
                    stream.poisoned = true;
                    return Err(incomplete(
                        "tool_use id redefined with a different name after use",
                    ));
                }
            }
        }
        let mut lines = lines.into_iter();
        for ((queued, span), bytes) in layer.queue.iter().zip(spans).zip(lines.by_ref()) {
            let entry = parse(&bytes, budget, cancel)?.ok_or_else(|| {
                SnapshotError::new(Status::Changed, "checkpointed event no longer parses")
            })?;
            let charge = charge_of(&entry);
            stream.queue.push_back(StreamSlot {
                index: queued.index,
                line: Some((span.into(), span.digest)),
                span: None,
                entry: Some(entry),
                projected: None,
                charge,
                pattern_ids: queued.pattern_ids.clone(),
                staging: budget
                    .reserve_staging(charge.saturating_add(size_of::<StreamSlot>()), cancel)?,
            });
        }
        self.counts = layer.reducer.counts;
        self.matched_items = layer.reducer.matched_items;
        self.coverage_complete = layer.reducer.coverage_complete;
        stream.parsed = layer.parsed;
        stream.decided = layer.decided;
        stream.emitted = layer.emitted;
        stream.last_emitted = layer.last_emitted;
        stream.last_hit = layer.last_hit;
        stream.stopped = layer.stopped;
        stream.committed = layer.committed;
        stream.sniffed = file.sniffed;
        source.seek(layer.committed)?;
        let results = HashMap::new();
        for (position, (replayed, bytes)) in layer.replay.iter().zip(lines).enumerate() {
            let entry = parse(&bytes, budget, cancel)?.ok_or_else(|| {
                SnapshotError::new(Status::Changed, "checkpointed event no longer parses")
            })?;
            let ids: Vec<&str> = entry
                .tool_results()
                .map(|result| result.tool_use_id.as_str())
                .collect();
            let names = resolve(&mut stream.names, &ids, false);
            emit(
                GrepEvent {
                    index: replayed.index,
                    entry: &entry,
                    pattern_ids: replayed.pattern_ids.as_deref(),
                    names: &names,
                    results: &results,
                    generation: &stream.generation,
                    opens_source: position == 0,
                    opens_window: replayed.opens_window,
                    charge: charge_of(&entry),
                    source_bytes: stream.source_bytes,
                },
                budget,
                cancel,
            )?;
        }
        stream.history = layer.replay;
        Ok(true)
    }
}

impl<'store> GrepStream<'store> {
    fn finished(&self, context: usize) -> bool {
        self.stopped
            .is_some_and(|hit| self.parsed > hit + context.max(1) && self.emitted > hit + context)
    }

    fn adopt(
        &mut self,
        file: &FileLayer,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        budget.extend_staging(
            &mut self.staging,
            file.names
                .iter()
                .map(|(id, name)| id.len() + name.len() + size_of::<(String, ToolName)>())
                .sum(),
            cancel,
        )?;
        self.names = file
            .names
            .iter()
            .map(|(id, name)| {
                (
                    id.clone(),
                    ToolName {
                        name: name.clone(),
                        referenced: false,
                    },
                )
            })
            .collect();
        self.names_base = file.committed;
        self.names_final = file.committed == self.size;
        self.prefix = self
            .proof
            .take()
            .unwrap_or_else(|| Prefix::adopt(self.prefix.span(), &file.prefix));
        Ok(())
    }

    fn validates(
        &mut self,
        record: &SourceRecord,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<Validity, SnapshotError> {
        let file = &record.file;
        if self.size < record.size
            || self.size == record.size && self.revision != record.revision
            || file.committed > record.size
            || file.fence.len() > FENCE_BYTES
            || file.fence.len() as u64 > file.committed
            || file.prefix.last().map_or(0, |(end, _)| *end) != file.committed
        {
            return Ok(Validity::Invalid);
        }
        let fence = source.read_span(
            &LineSpan {
                offset: file.committed - file.fence.len() as u64,
                len: file.fence.len(),
                terminated: false,
            },
            budget,
            cancel,
        )?;
        if fence != file.fence {
            return Ok(Validity::Invalid);
        }
        if self.size == record.size {
            return Ok(Validity::Valid);
        }
        if file.committed > budget.validation_remaining() as u64 {
            return Ok(Validity::Unverified);
        }
        self.proof = source.validate_prefix(&file.prefix, self.prefix.span(), budget, cancel)?;
        source.verify()?;
        Ok(if self.proof.is_some() {
            Validity::Valid
        } else {
            Validity::Invalid
        })
    }

    fn reverify(
        &self,
        grown: [SourceStamp; 2],
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        let prefix = if self.raw {
            let fence = LineSpan {
                offset: self.committed - self.fence.len() as u64,
                len: self.fence.len(),
                terminated: false,
            };
            source.revalidate_span(&fence, budget, cancel)? == self.fence
        } else {
            let tail = self.tail.map_or(0, |(line, _)| line.len);
            if self.frozen || self.prefix.end() as usize + tail > budget.validation_remaining() {
                return Err(incomplete(
                    "source grew during the scan and its prefix exceeds the validation cap",
                ));
            }
            source
                .validate_prefix(&self.prefix.segments(), self.prefix.span(), budget, cancel)?
                .is_some()
        };
        let intact = prefix
            && match self.tail {
                Some((line, sum)) => digest(&source.revalidate_span(&line, budget, cancel)?) == sum,
                None => true,
            }
            && source.observe()? == grown;
        if intact {
            Ok(())
        } else {
            Err(SnapshotError::new(
                Status::Changed,
                "source rewritten while it grew during the scan",
            ))
        }
    }

    fn capture(&self, grep: &GrepReducer<'store>) -> Option<(FileLayer, QueryLayer)> {
        if self.frozen {
            return None;
        }
        Some((
            FileLayer {
                committed: self.committed,
                fence: self.fence.clone(),
                sniffed: self.sniffed,
                events: self.parsed,
                names: self
                    .names
                    .iter()
                    .map(|(id, slot)| (id.clone(), slot.name.clone()))
                    .collect(),
                prefix: self.prefix.segments(),
                index: None,
            },
            QueryLayer {
                key: self.query_key.clone()?,
                indexed: self.feeding,
                committed: self.committed,
                parsed: self.parsed,
                decided: self.decided,
                emitted: self.emitted,
                last_emitted: self.last_emitted,
                last_hit: self.last_hit,
                stopped: self.stopped,
                reducer: grep.state(),
                referenced: self
                    .names
                    .iter()
                    .filter(|(_, slot)| slot.referenced)
                    .map(|(id, slot)| (id.clone(), slot.name.clone()))
                    .collect(),
                replay: self.history.clone(),
                queue: self
                    .queue
                    .iter()
                    .map(|slot| Queued {
                        index: slot.index,
                        span: slot.line.map(|(line, digest)| span(line, digest)),
                        pattern_ids: slot.pattern_ids.clone(),
                    })
                    .collect(),
            },
        ))
    }

    fn commit(
        &mut self,
        line: LineSpan,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        let extends = !self.raw && line.offset >= self.prefix.end() && !self.frozen;
        if let Some(open) = self.prefix.unread().filter(|_| extends) {
            if open.len > budget.validation_remaining() {
                self.frozen = true;
            } else if !self
                .prefix
                .seed(&source.revalidate_span(&open, budget, cancel)?)
            {
                self.poisoned = true;
                return Err(SnapshotError::new(
                    Status::Changed,
                    "source changed under its checkpoint",
                ));
            }
        }
        let bytes = source.bytes(&line);
        self.committed = line.end();
        if extends && !self.frozen {
            self.prefix.write(bytes);
            self.prefix.write(b"\n");
        }
        let tail = &bytes[bytes.len().saturating_sub(FENCE_BYTES - 1)..];
        self.fence.extend_from_slice(tail);
        self.fence.push(b'\n');
        let excess = self.fence.len().saturating_sub(FENCE_BYTES);
        self.fence.drain(..excess);
        match &mut self.builder {
            Some(builder) => {
                builder.commit(self.committed, &self.fence, self.sniffed, budget, cancel)
            }
            None => Ok(()),
        }
    }

    fn feed<E>(
        &mut self,
        grep: &mut GrepReducer<'store>,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
        emit: &mut E,
    ) -> Result<(), SnapshotError>
    where
        E: FnMut(
            GrepEvent<'_>,
            &mut ScanBudget<'store>,
            &Cancellation,
        ) -> Result<(), SnapshotError>,
    {
        let Some(blocks) = self
            .index
            .as_ref()
            .filter(|reader| self.parsed <= reader.layer.events)
            .map(IndexReader::blocks)
        else {
            return Ok(());
        };
        self.feeding = true;
        for block in 0..blocks {
            let reader = self.index.as_ref().expect("index open");
            let events = reader.events(block);
            if events.end <= self.parsed {
                continue;
            }
            let read = reader
                .candidate(block)
                .then(|| reader.read(block, budget, cancel))
                .transpose()?;
            let (mut projected, _staging) = match read {
                Some((projected, staging)) => (Some(projected.into_iter()), Some(staging)),
                None => (None, None),
            };
            for index in events {
                let next = projected.as_mut().and_then(Iterator::next);
                if index < self.parsed {
                    continue;
                }
                self.push_indexed(index, next, budget, cancel)?;
                self.decide(grep, false, source, budget, cancel)?;
                self.emit(grep, false, source, budget, cancel, emit)?;
                if self.finished(grep.options.context) {
                    return Ok(());
                }
            }
        }
        let layer = &self.index.as_ref().expect("index open").layer;
        self.committed = layer.committed;
        self.fence.clone_from(&layer.fence);
        self.sniffed = layer.sniffed;
        self.feeding = false;
        source.seek(self.committed)
    }

    fn push_indexed(
        &mut self,
        index: usize,
        projected: Option<Projected>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        let charge = projected.as_ref().map_or(0, Projected::bytes);
        let staging =
            budget.reserve_staging(charge.saturating_add(size_of::<StreamSlot>()), cancel)?;
        self.queue.push_back(StreamSlot {
            index,
            line: None,
            span: None,
            entry: None,
            projected,
            charge,
            pattern_ids: None,
            staging,
        });
        self.parsed += 1;
        Ok(())
    }

    fn push(
        &mut self,
        line: LineSpan,
        digest: u64,
        entry: Entry,
        projected: Option<Projected>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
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
        let charge = charge_of(&entry);
        let staging =
            budget.reserve_staging(charge.saturating_add(size_of::<StreamSlot>()), cancel)?;
        let tools: Vec<_> = entry
            .tool_uses()
            .map(|tool| (tool.id.as_str(), tool.name.as_str()))
            .collect();
        self.declare(&tools, budget, cancel)?;
        self.queue.push_back(StreamSlot {
            index: self.parsed,
            line: Some((line, digest)),
            span: None,
            entry: Some(entry),
            projected,
            charge,
            pattern_ids: None,
            staging,
        });
        self.parsed += 1;
        Ok(())
    }

    fn skip(
        &mut self,
        line: LineSpan,
        bytes: &[u8],
        names: bool,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        if !object_line(bytes) {
            return Ok(());
        }
        budget.charge_projection(0, 1, cancel)?;
        if names && memmem::find(bytes, b"\"tool_use\"").is_some() {
            let declared = declared_tools(bytes);
            let tools: Vec<_> = declared
                .iter()
                .map(|(id, name)| (id.as_str(), name.as_str()))
                .collect();
            self.declare(&tools, budget, cancel)?;
        }
        let staging = budget.reserve_staging(size_of::<StreamSlot>(), cancel)?;
        self.queue.push_back(StreamSlot {
            index: self.parsed,
            line: None,
            span: Some(line),
            entry: None,
            projected: None,
            charge: 0,
            pattern_ids: None,
            staging,
        });
        self.parsed += 1;
        Ok(())
    }

    fn declare(
        &mut self,
        tools: &[(&str, &str)],
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        if self.names_final {
            return Ok(());
        }
        let mut bytes = 0usize;
        for &(id, name) in tools {
            match self.names.get(id) {
                Some(slot) if slot.name == name => {}
                Some(slot) if slot.referenced => {
                    self.poisoned = true;
                    return Err(incomplete(
                        "tool_use id redefined with a different name after use",
                    ));
                }
                Some(_) => bytes = bytes.saturating_add(name.len()),
                None => {
                    bytes = bytes
                        .saturating_add(id.len())
                        .saturating_add(name.len())
                        .saturating_add(size_of::<(String, ToolName)>())
                }
            }
        }
        budget.extend_staging(&mut self.staging, bytes, cancel)?;
        for &(id, name) in tools {
            self.names
                .entry(id.to_owned())
                .and_modify(|slot| name.clone_into(&mut slot.name))
                .or_insert_with(|| ToolName {
                    name: name.to_owned(),
                    referenced: false,
                });
        }
        Ok(())
    }

    fn decide(
        &mut self,
        grep: &mut GrepReducer<'store>,
        eof: bool,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        let filtering = grep.tool_names.is_some();
        let errors = grep.options.errors;
        while self.stopped.is_none() && self.decided < self.parsed {
            let position = self.decided - self.emitted;
            let skipped = self.queue[position].span.is_some();
            if errors && !skipped && !self.settle(position, eof, source, budget, cancel)? {
                break;
            }
            let slot = &self.queue[position];
            let lookup = filtering && !skipped && slot.is_user();
            let ids = slot.results();
            if lookup && !eof && unresolved(&self.names, &ids) {
                break;
            }
            let names = if lookup {
                resolve(&mut self.names, &ids, true)
            } else {
                HashMap::new()
            };
            let searched = match (&slot.projected, &slot.entry) {
                _ if skipped => None,
                (Some(projected), _) => Some(Searched::Projected(projected)),
                (None, Some(entry)) => Some(Searched::Entry(entry)),
                (None, None) => None,
            };
            let results = match &slot.entry {
                _ if !errors => HashMap::new(),
                Some(Entry::User(user)) => user
                    .tool_results()
                    .map(|block| {
                        let id = block.tool_use_id.as_str();
                        let metadata = tool_result_metadata(user.meta.timestamp, Some(block), None);
                        (
                            id,
                            GrepResultMetadata {
                                tool: names.get(id).copied().unwrap_or_default(),
                                is_error: metadata.is_error,
                                denied: metadata.denied,
                                duration_ms: metadata.duration_ms,
                            },
                        )
                    })
                    .collect(),
                _ => joined(&self.queue, position).0,
            };
            let matched = match searched {
                Some(searched) => {
                    grep.matches(searched, slot.charge, &names, &results, budget, cancel)?
                }
                None => {
                    grep.mark_skipped_patterns();
                    None
                }
            };
            drop(results);
            drop(names);
            let slot = &mut self.queue[position];
            slot.projected = None;
            if let Some((matched, _match_staging)) = matched {
                slot.pattern_ids =
                    Some(grep.commit_matches(&matched, &mut slot.staging, budget, cancel)?);
                if grep.satisfied() {
                    self.stopped = Some(slot.index);
                }
            }
            self.decided += 1;
        }
        Ok(())
    }

    fn settle(
        &mut self,
        position: usize,
        eof: bool,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<bool, SnapshotError> {
        loop {
            match joined(&self.queue, position).1 {
                Join::Settled => return Ok(true),
                Join::Open => return Ok(eof),
                Join::Unloaded(at) => self.load(at, source, budget, cancel)?,
            }
        }
    }

    fn load(
        &mut self,
        position: usize,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
    ) -> Result<(), SnapshotError> {
        let (line, sum, bytes) = match self.queue[position].span {
            Some(line) => {
                let bytes = source.read_span(&line, budget, cancel)?;
                (line, digest(&bytes), bytes)
            }
            None => {
                let reader = self
                    .index
                    .as_ref()
                    .expect("unparsed slots come from an index or a skipped line");
                let (line, sum) = reader.row(self.queue[position].index, budget, cancel)?;
                let bytes = source.read_span(&line, budget, cancel)?;
                if digest(&bytes) != sum {
                    return Err(reader.damage());
                }
                (line, sum, bytes)
            }
        };
        let entry = match parse(&bytes, budget, cancel)? {
            Some(entry) => entry,
            None if self.queue[position].span.is_some() => {
                return Err(SnapshotError::new(
                    Status::Changed,
                    "skipped line no longer parses as an event",
                ))
            }
            None => return Err(self.index.as_ref().expect("indexed slot").damage()),
        };
        let charge = charge_of(&entry);
        let slot = &mut self.queue[position];
        budget.extend_staging(&mut slot.staging, charge, cancel)?;
        slot.line = Some((line, sum));
        slot.charge = charge;
        slot.entry = Some(entry);
        Ok(())
    }

    fn emit<E>(
        &mut self,
        grep: &GrepReducer<'store>,
        eof: bool,
        source: &mut SourceStream<'store>,
        budget: &mut ScanBudget<'store>,
        cancel: &Cancellation,
        emit: &mut E,
    ) -> Result<(), SnapshotError>
    where
        E: FnMut(
            GrepEvent<'_>,
            &mut ScanBudget<'store>,
            &Cancellation,
        ) -> Result<(), SnapshotError>,
    {
        let context = grep.options.context;
        let with_result = grep.options.with_result;
        while let Some(slot) = self.queue.front() {
            let index = slot.index;
            let finalized = match self.stopped {
                Some(hit) => index <= hit + context,
                None => index < self.decided && (eof || self.decided > index + context),
            };
            if !finalized {
                break;
            }
            let windowed = self.last_hit.is_some_and(|hit| index - hit <= context)
                || self
                    .queue
                    .iter()
                    .take(context + 1)
                    .any(|slot| slot.pattern_ids.is_some());
            if windowed {
                if self.queue[0].entry.is_none() {
                    self.load(0, source, budget, cancel)?;
                }
                if with_result && !self.settle(0, eof, source, budget, cancel)? {
                    break;
                }
                let slot = &self.queue[0];
                let entry = slot.entry.as_ref().expect("windowed slots are loaded");
                let ids: Vec<&str> = entry
                    .tool_results()
                    .map(|result| result.tool_use_id.as_str())
                    .collect();
                if self.render_names && !eof && unresolved(&self.names, &ids) {
                    break;
                }
                let (line, digest) = slot.line.expect("loaded slots carry their line");
                let opens_window = self.last_emitted.is_none_or(|last| last + 1 != index);
                budget.extend_staging(&mut self.staging, size_of::<Replayed>(), cancel)?;
                let results = if with_result {
                    joined(&self.queue, 0).0
                } else {
                    HashMap::new()
                };
                let names = resolve(&mut self.names, &ids, self.render_names);
                emit(
                    GrepEvent {
                        index,
                        entry,
                        pattern_ids: slot.pattern_ids.as_deref(),
                        names: &names,
                        results: &results,
                        generation: &self.generation,
                        opens_source: self.last_emitted.is_none(),
                        opens_window,
                        charge: slot.charge,
                        source_bytes: self.source_bytes,
                    },
                    budget,
                    cancel,
                )?;
                self.history.push(Replayed {
                    index,
                    span: span(line, digest),
                    pattern_ids: slot.pattern_ids.clone(),
                    opens_window,
                });
                self.last_emitted = Some(index);
            }
            if self.queue[0].pattern_ids.is_some() {
                self.last_hit = Some(index);
            }
            self.queue.pop_front();
            self.emitted += 1;
        }
        Ok(())
    }
}
