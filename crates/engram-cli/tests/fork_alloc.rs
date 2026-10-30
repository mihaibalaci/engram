//! The transcript index reads a 3 MiB text block without allocating for its text.
//!
//! The index module is included from the source tree (it depends only on `std`, `serde` and
//! `serde_json`) so that this test crate can install a counting allocator, which the CLI crate
//! itself cannot (`#![forbid(unsafe_code)]`). Synthetic text only: it starts with `FIXTURE`.
#![allow(dead_code)]

#[path = "../src/fork/index.rs"]
mod index;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    static CURRENT: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

// SAFETY: forwards every call to the system allocator and only updates thread-local counters,
// which are const-initialised (no allocation, no destructor) so the allocator never re-enters.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        grow(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        shrink(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        shrink(layout.size());
        grow(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

fn grow(n: usize) {
    let _ = CURRENT.try_with(|c| {
        c.set(c.get() + n as isize);
        let _ = PEAK.try_with(|p| p.set(p.get().max(c.get())));
    });
}

fn shrink(n: usize) {
    let _ = CURRENT.try_with(|c| c.set(c.get() - n as isize));
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// The most bytes live above the starting point while `f` ran, on this thread.
fn peak_during<T>(f: impl FnOnce() -> T) -> (T, isize) {
    let start = CURRENT.with(Cell::get);
    PEAK.with(|p| p.set(start));
    let out = f();
    let peak = PEAK.with(Cell::get) - start;
    (out, peak)
}

const THREE_MIB: usize = 3 * 1024 * 1024;

fn line_with(text: &str) -> Vec<u8> {
    format!(
        r#"{{"type":"user","uuid":"FIXTURE-1","sessionId":"11111111-2222-3333-4444-555555555555","message":{{"role":"user","content":"{text}"}}}}"#
    )
    .into_bytes()
}

#[test]
fn a_three_megabyte_text_block_allocates_nothing_for_its_text() {
    let line = line_with(&format!("FIXTURE {}", "x".repeat(THREE_MIB)));
    assert!(line.len() > THREE_MIB);
    let (item, peak) = peak_during(|| index::parse_line(&line));
    let rec = match item {
        index::Item::Rec(r) => r,
        other => panic!("not a record: {other:?}"),
    };
    assert!(rec.text_content);
    eprintln!("plain 3 MiB text: peak {peak} bytes");
    assert!(
        peak < 64 * 1024,
        "parsing a 3 MiB text block peaked at {peak} bytes above the line itself"
    );
}

#[test]
fn a_three_megabyte_text_block_in_a_block_array_allocates_nothing_for_its_text() {
    let text = format!("FIXTURE {}", "y".repeat(THREE_MIB));
    let line = format!(
        r#"{{"type":"assistant","uuid":"FIXTURE-2","message":{{"content":[{{"type":"text","text":"{text}"}},{{"type":"tool_use","id":"FIXTURE-t","input":{{"a":"{text}"}}}}]}}}}"#
    )
    .into_bytes();
    let (item, peak) = peak_during(|| index::parse_line(&line));
    let rec = match item {
        index::Item::Rec(r) => r,
        other => panic!("not a record: {other:?}"),
    };
    assert_eq!(rec.tool_uses, ["FIXTURE-t"]);
    assert!(peak < 64 * 1024, "peaked at {peak} bytes");
}

#[test]
fn a_text_block_with_escapes_costs_at_most_its_own_size_once() {
    // serde_json decodes an escaped string into one scratch buffer the size of that string.
    let line = line_with(&format!("FIXTURE {}", "a\\nb".repeat(THREE_MIB / 4)));
    let (item, peak) = peak_during(|| index::parse_line(&line));
    assert!(matches!(item, index::Item::Rec(_)));
    eprintln!("escaped 3 MiB text: peak {peak} bytes");
    assert!(
        peak < (THREE_MIB as isize) * 2,
        "peaked at {peak} bytes for a {} byte line",
        line.len()
    );
}

#[test]
fn indexing_a_file_holds_one_line_and_the_index_not_the_file() {
    // 40 lines of 256 KiB: the file is 10 MiB, the largest line is 256 KiB.
    let mut file = Vec::new();
    for i in 0..40 {
        file.extend_from_slice(&line_with(&format!(
            "FIXTURE {i} {}",
            "z".repeat(256 * 1024)
        )));
        file.push(b'\n');
    }
    let len = file.len() as u64;
    let (idx, peak) = peak_during(|| index::index(file.as_slice(), len, index::MAX_LINE).unwrap());
    assert_eq!(idx.entries.len(), 40);
    assert!(
        peak < 3 * 1024 * 1024,
        "indexing a {len} byte file peaked at {peak} bytes"
    );
}
#[test]
fn many_large_lines_that_mention_the_prompt_id_are_not_kept_in_memory() {
    // 40 lines of 256 KiB that all name FIXTURE-1 but belong to another session: the search
    // parses each and keeps none, so memory stays near the largest line, not the 10 MiB file.
    let mut file = Vec::new();
    for i in 0..40 {
        let line = line_with(&format!("FIXTURE {i} {}", "z".repeat(256 * 1024)));
        file.extend_from_slice(
            String::from_utf8(line)
                .unwrap()
                .replace("11111111-2222-3333-4444-555555555555", "FIXTURE-other")
                .as_bytes(),
        );
        file.push(b'\n');
    }
    let len = file.len() as u64;
    let (hits, peak) = peak_during(|| {
        index::records_naming(
            file.as_slice(),
            len,
            index::MAX_LINE,
            "FIXTURE-1",
            "11111111-2222-3333-4444-555555555555",
        )
        .unwrap()
    });
    assert!(hits.is_empty());
    assert!(
        peak < 3 * 1024 * 1024,
        "searching a {len} byte file peaked at {peak} bytes"
    );
}
