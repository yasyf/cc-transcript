use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::io::{self, BufReader, Read};
use std::time::{Duration, Instant};

use cc_transcript_core::load::scan_reader;

struct Counting;

struct Record {
    armed: bool,
    live: isize,
    peak: isize,
}

impl Record {
    const fn new(armed: bool) -> Self {
        Self {
            armed,
            live: 0,
            peak: 0,
        }
    }
}

thread_local! {
    static RECORD: RefCell<Record> = const { RefCell::new(Record::new(false)) };
}

fn note(delta: isize) {
    let _ = RECORD.try_with(|record| {
        if let Ok(mut record) = record.try_borrow_mut() {
            if record.armed {
                record.live += delta;
                if record.live > record.peak {
                    record.peak = record.live;
                }
            }
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size() as isize);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note(-(layout.size() as isize));
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size as isize - layout.size() as isize);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn measured<R>(op: impl FnOnce() -> R) -> (R, usize) {
    RECORD.with(|record| *record.borrow_mut() = Record::new(true));
    let result = op();
    let record =
        RECORD.with(|record| std::mem::replace(&mut *record.borrow_mut(), Record::new(false)));
    (result, record.peak.max(0) as usize)
}

fn line(parts: &[&str]) -> String {
    let mut out = parts.concat();
    out.push('\n');
    out
}

struct SyntheticStream {
    start_chunk: Vec<u8>,
    turn_chunk: Vec<u8>,
    giant_chunk: Vec<u8>,
    compact_chunk: Vec<u8>,
    stage: u8,
    remaining: usize,
    offset: usize,
    total_bytes: u64,
}

impl SyntheticStream {
    fn new() -> Self {
        let a600 = "a".repeat(600);
        let s320 = "s".repeat(320);
        let pad8k = "x".repeat(8 * 1024);
        let pad512k = "y".repeat(512 * 1024);
        let h50 = "h".repeat(50);
        let c400 = "c".repeat(400);
        let k200 = "k".repeat(200);

        let mut start_chunk = String::new();
        start_chunk.push_str(&line(&[
            r#"{"type":"attachment","attachment":{"type":"instructions"},"#,
            r#""rendered":[{"content":""#,
            &a600,
            r#""}]}"#,
        ]));
        start_chunk.push_str(&line(&[
            r#"{"type":"attachment","attachment":{"type":"skill_listing","content":""#,
            &s320,
            r#""}}"#,
        ]));

        let mut turn_chunk = String::new();
        let user_line = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"run\"}}\n";
        turn_chunk.push_str(user_line);
        turn_chunk.push_str(&line(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":"#,
            r#"[{"type":"text","text":""#,
            &pad8k,
            r#""}]}}"#,
        ]));
        turn_chunk.push_str(&line(&[
            r#"{"type":"user","message":{"role":"user","content":"#,
            r#"[{"type":"tool_result","tool_use_id":"t1","content":""#,
            &pad8k,
            r#""}]}}"#,
        ]));
        turn_chunk.push_str(&line(&[
            r#"{"type":"attachment","attachment":{"type":"hook_additional_context","#,
            r#""hookEvent":"UserPromptSubmit","hookName":"UserPromptSubmit","#,
            r#""content":[""#,
            &h50,
            r#""]}}"#,
        ]));
        turn_chunk.push_str(&line(&[
            r#"{"type":"attachment","attachment":{"type":"hook_success","#,
            r#""hookEvent":"PostToolUse","hookName":"PostToolUse:Bash","content":""}}"#,
        ]));

        let giant_chunk = line(&[
            r#"{"type":"assistant","message":{"role":"assistant","content":"#,
            r#"[{"type":"text","text":""#,
            &pad512k,
            r#""}]}}"#,
        ]);

        let mut compact_chunk = String::new();
        let boundary = "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n";
        compact_chunk.push_str(boundary);
        compact_chunk.push_str(&line(&[
            r#"{"type":"user","isCompactSummary":true,"#,
            r#""message":{"role":"user","content":""#,
            &c400,
            r#""}}"#,
        ]));
        compact_chunk.push_str(&line(&[
            r#"{"type":"attachment","attachment":{"type":"invoked_skills","#,
            r#""skills":[{"name":"alpha","content":""#,
            &k200,
            r#""}]}}"#,
        ]));

        Self {
            start_chunk: start_chunk.into_bytes(),
            turn_chunk: turn_chunk.into_bytes(),
            giant_chunk: giant_chunk.into_bytes(),
            compact_chunk: compact_chunk.into_bytes(),
            stage: 0,
            remaining: 1,
            offset: 0,
            total_bytes: 0,
        }
    }
}

impl Read for SyntheticStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let chunk = match self.stage {
                0 => &self.start_chunk,
                1 | 4 => &self.turn_chunk,
                2 => &self.giant_chunk,
                3 | 5 => &self.compact_chunk,
                _ => return Ok(0),
            };
            if self.offset < chunk.len() {
                let n = (chunk.len() - self.offset).min(buf.len());
                buf[..n].copy_from_slice(&chunk[self.offset..self.offset + n]);
                self.offset += n;
                self.total_bytes += n as u64;
                return Ok(n);
            }
            self.offset = 0;
            if self.remaining > 1 {
                self.remaining -= 1;
            } else {
                self.stage += 1;
                self.remaining = match self.stage {
                    1 | 4 => 2000,
                    _ => 1,
                };
            }
        }
    }
}

#[test]
fn streams_large_transcript_in_bounded_time_and_heap() {
    let stream = SyntheticStream::new();
    let started = Instant::now();
    let ((load, streamed_bytes), peak_heap) = measured(|| {
        let mut reader = BufReader::with_capacity(64 * 1024, stream);
        let load = scan_reader(&mut reader).unwrap();
        (load, reader.into_inner().total_bytes)
    });
    let elapsed = started.elapsed();

    assert!(streamed_bytes > 64 * 1024 * 1024);
    assert!(
        peak_heap < 4 * 1024 * 1024,
        "peak heap {peak_heap} bytes while streaming {streamed_bytes} bytes"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "elapsed {elapsed:?} while streaming {streamed_bytes} bytes"
    );

    assert_eq!(load.starts, 1);
    assert_eq!(load.compactions, 2);
    assert_eq!(load.turns, 4000);
    assert_eq!(load.start["instructions"].bytes, 600);
    assert_eq!(load.start["skill_listing"].bytes, 320);
    assert_eq!(load.compaction["compact_summary"].bytes, 800);
    assert_eq!(load.compaction["invoked_skill:alpha"].bytes, 400);
    assert_eq!(load.per_turn["UserPromptSubmit"].count, 4000);
    assert_eq!(load.per_turn["UserPromptSubmit"].bytes, 200_000);
}
