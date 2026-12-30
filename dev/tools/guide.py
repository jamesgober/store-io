#!/usr/bin/env python3
"""Writes tests/guide.rs: every Rust example of docs/GUIDE.md and README.md
as a function, so each build of the tests compiles them.

usage: python dev/tools/guide.py

The guide shows calls, not declarations: PARAMS gives each example the
values its text assumes, in the documents' order, beside the example's first
line of code (a change there must be looked at). tests/guide.rs itself fails
if an example and its copy differ, or if a document gains one.
"""

import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[2]

GUIDE = [
    ("let store = Store::create(", ""),
    ("let store = Store::open(", ""),
    ("let pages = store.provision_page_region(", "store: Store, page_bytes: Vec<u8>, mut buf: Vec<u8>"),
    ("let (pos, receipt) = wal.append_durable(&record)?;", "wal: AppendRegion, record: Vec<u8>, a: Vec<u8>, b: Vec<u8>, encode_into: fn(&mut [u8])"),
    ("let log = wal.combining()?;", "wal: AppendRegion, record: Vec<u8>"),
    ("let manifest = store.provision_slot(", "store: Store, encoded: Vec<u8>"),
    ("let opts = DirectoryOptions::default()", ""),
    ("meta.replace_batch(", "meta: Directory, manifest: Vec<u8>, options: Vec<u8>"),
    ("let store = Store::open_readonly(", ""),
    ("let store = Store::open(", ""),
    ("let wal = store.append_region(", "store: Store, mut my_log: MyLog"),
    ("let store = Store::open(", "end_of_valid: u64"),
    ('println!("{}", store.report());', "store: Store"),
    ("let opts = StoreOptions::default()", ""),
    ("let health = store.health();", "store: Store"),
    ("if store.report().shared() ==", "store: Store"),
    ("let mut r = store.reserve_for(", "store: Store"),
    ("let opts = StoreOptions::default().with_numa(", ""),
    ("const DEPTH: usize = 32;", "store: Store, pages: PageRegion, dirty_pages: Vec<Page>"),
    ("let report = store_io::copy_store(", ""),
    ("let check = store_io::verify_copy(", ""),
    ("let opts = CopyOptions::default().with_share(", ""),
    ("for u in store.unavailable_regions() {", "store: Store"),
    ("let stale = store.report()", "store: Store"),
    ("let report = store_io::copy_store(", ""),
    ("let (_at, value) = values.append_durable(", "values: AppendRegion, index: AppendRegion"),
    ("let set = StoreSet::new(", "data_store: Store, index_store: Store, data: AppendRegion, index: AppendRegion, value: &[u8], entry: &[u8]"),
    ("let (_at, value) = values.append_durable(", "set: StoreSet, values: AppendRegion, index: AppendRegion"),
    ("let copies = set.ditto(", "set: StoreSet, log_a: AppendRegion, log_b: AppendRegion, record: &[u8]"),
    ("let region = store.provision_shadow_region(", "store: Store, page_a: Vec<u8>, page_b: Vec<u8>, log_pos: u64"),
    ("let hold = store.commit_hold();", "store: Store"),
    ("let pages = store.page_region(", "store: Store"),
    ("let store = store_io::Store::open(", ""),
]
README = [("let store = Store::create(", ""), ("let store = Store::open(", "mut my_log: MyLog")]

HEAD = '''//! Every Rust example of `docs/GUIDE.md` and `README.md`, compiled.
//!
//! Written by `dev/tools/guide.py`: run it after changing an example. The
//! examples are compiled, never run; the one test here fails if a document's
//! example and its copy differ.

#![cfg(any(windows, target_os = "linux", target_os = "macos"))]
#![allow(clippy::all, clippy::pedantic, clippy::restriction)]
#![allow(unused, unused_results, missing_docs)]

use std::result::Result;

use store_io::*;

type Tried = Result<(), Error>;

/// The guide's stand-ins for a caller's own code.
struct MyLog;
enum Parsed {
    More(u64),
    End,
}
impl MyLog {
    fn parse(&mut self, _offset: u64, _bytes: &[u8]) -> Parsed {
        Parsed::End
    }
    fn record_at(&mut self, _at: u64, _bytes: &[u8]) -> Option<usize> {
        None
    }
    fn note_hole(&mut self, _start: u64, _end: u64) {}
}
struct Page {
    pos: RegionPos,
    bytes: Vec<u8>,
}
fn checksum(_before: u32, _bytes: &[u8]) -> u32 {
    0
}
fn replay(_payload: &[u8]) {}
const LONGEST: usize = 1 << 20;
fn record(_tag: u64, _receipt: Option<DurableReceipt>) {}
fn ship(_offset: u64, _bytes: &[u8]) {}
const TENANT_42: u32 = 42;
'''

TAIL = '''
/// A text's lines without their indentation or blank ones.
fn lines(text: &str) -> Vec<&str> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect()
}

/// A document's Rust examples.
fn examples(text: &str) -> Vec<Vec<&str>> {
    let mut parts = text.split("\\n```rust");
    let _before = parts.next();
    parts
        .map(|p| lines(p.split("\\n```").next().unwrap_or("")))
        .collect()
}

#[test]
fn test_the_documents_examples_are_the_ones_compiled() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let here = std::fs::read_to_string(root.join("tests/guide.rs")).unwrap();
    for (name, doc) in [("guide", "docs/GUIDE.md"), ("readme", "README.md")] {
        // The published crate carries the tests and no guide.
        if !root.join("docs").is_dir() && doc.starts_with("docs/") {
            continue;
        }
        let text = std::fs::read_to_string(root.join(doc)).unwrap();
        let of_doc = examples(&text);
        assert!(!of_doc.is_empty(), "{doc}");
        for (i, want) in of_doc.iter().enumerate() {
            let mark = format!("// {name} {}\\n", i + 1);
            let copy = here
                .split(&mark)
                .nth(1)
                .and_then(|c| c.split("// end\\n").next())
                .unwrap_or_else(|| panic!("{doc}: example {} is not compiled", i + 1));
            assert_eq!(&lines(copy), want, "{doc}, example {}", i + 1);
        }
        let mark = format!("// {name} {}\\n", of_doc.len() + 1);
        assert_eq!(here.matches(&mark).count(), 0, "{doc}: more copies");
    }
}
'''


def examples(path):
    out, body = [], None
    for line in (ROOT / path).read_text(encoding="utf-8").splitlines():
        if body is None and line.startswith("```rust"):
            body = []
        elif body is not None and line.startswith("```"):
            out.append(body)
            body = None
        elif body is not None:
            body.append(line)
    return out


def main():
    text = HEAD
    for name, path, params in (("guide", "docs/GUIDE.md", GUIDE), ("readme", "README.md", README)):
        found = examples(path)
        assert len(found) == len(params), f"{path}: {len(found)} examples, {len(params)} in the list"
        for n, (body, (first, args)) in enumerate(zip(found, params), 1):
            code = [l for l in body if l and not l.startswith(("//", "use "))]
            assert code[0].startswith(first), f"{path}, example {n}: starts {code[0]!r}, not {first!r}"
            inner = "\n".join(f"    {l}" if l else "" for l in body)
            text += f"\n#[rustfmt::skip]\nfn {name}_{n}({args}) -> Tried {{\n    // {name} {n}\n{inner}\n    // end\n    Ok(())\n}}\n"
    (ROOT / "tests/guide.rs").write_text(text + TAIL, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
