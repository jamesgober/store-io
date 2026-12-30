<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>store-io</b>
    <br>
    <sub><sup>DURABLE STORAGE I/O</sup></sub>
</h1>

<div align="center">
    <a href="https://crates.io/crates/store-io"><img alt="Crates.io" src="https://img.shields.io/crates/v/store-io"></a>
    <a href="https://crates.io/crates/store-io"><img alt="Downloads" src="https://img.shields.io/crates/d/store-io?color=%230099ff"></a>
    <a href="https://docs.rs/store-io"><img alt="docs.rs" src="https://img.shields.io/docsrs/store-io"></a>
    <a href="https://github.com/jamesgober/store-io/actions"><img alt="CI" src="https://github.com/jamesgober/store-io/actions/workflows/ci.yml/badge.svg"></a>
    <a href="https://github.com/rust-lang/rfcs/blob/master/text/2495-min-rust-version.md"><img alt="MSRV" src="https://img.shields.io/badge/MSRV-1.85%2B-blue"></a>
</div>

<br>

<div align="left">
    <p>
        store-io is the storage I/O layer for Rust databases and storage engines. It moves caller bytes between memory and media on Linux, Windows and macOS, and proves when they are durable. Each volume is classed from evidence the device itself reports; every durable write or barrier produces an unforgeable receipt; the first failed write or flush stops the device's barrier domain cold. It never frames, parses, truncates or repairs caller data, and it never hides latency behind timers or group-commit windows.
    </p>
    <br>
    <hr>
    <p>
        <strong>MSRV is 1.85+</strong> (Rust 2024 edition).
    </p>
    <blockquote>
        <strong>Status: 0.9.2, the alpha, with several devices, background pacing, read streams, export and import, copies that share blocks, copy-and-swap, write combining, shadow paging, many-file directory batches, NUMA placement, and flush-sharing results per file system.</strong> The simple and batch APIs on Windows, Linux and macOS, plus the <code>Submitter</code>: many reads and writes in flight from one thread, with the same receipts and fail-stop rules. On Linux, io_uring through store-io's own binding (never on the kernel's worker threads), chosen at run time with a synchronous fallback. On macOS, APFS with <code>F_FULLFSYNC</code> for every flush; a store on APFS on the Mac's own drive is meant to be flush-required, not yet confirmed on real hardware, and anything else is Unverified or Unsafe (<code>docs/PLATFORMS.md</code> section 5). Container format 2: a paged region table (65,536 regions by default) and regions that can grow; a store made before 0.5 (format 1) opens read-only and moves to format 2 with <code>store-io copy</code> (or <code>copy_store</code>); a store whose region table is damaged still opens, the damage reported and nothing guessed, with three ways out (repair an entry, accept a rolled-back page, or copy what can be copied: <code>docs/GUIDE.md</code> section 15). Evidence-based durability classes, receipts, scans, recycle and release, reservations and directory mode. <code>0.x</code> releases make no compatibility promise, the on-disk format included; the SemVer promise starts at <code>1.0</code>. No drive's power has been cut to test it yet, so no receipt says <code>Certified</code>. New in 0.6: several devices (a barrier across stores, dependent and ditto writes), pacing of background I/O against commits, read streams and prefetch, and export and import (to a directory as a backup, or straight into a new store); 0.6.1 brings an export to 80% or more of fio reading and writing the same device at once, gated in CI; 0.6.2 brings copies that share blocks (XFS with reflink, btrfs) and <code>Store::unshare</code>; 0.6.3 brings copy-and-swap: a copy put in its source's place in one rename, only if neither has changed (<code>swap_into</code>, <code>store-io swap</code>); 0.6.4 brings write combining: small records from many callers in one write (<code>AppendRegion::combining()</code>); 0.6.5 brings shadow paging: many pages changed in one transaction, a crash leaving the old version or the new one whole (<code>provision_shadow_region</code>); 0.6.6 brings many files replaced with one directory flush (<code>Directory::replace_batch</code>), and reads that keep files open; 0.6.7 brings buffers and the flush thread on the device's NUMA node (<code>NumaPolicy::DeviceNode</code>), and a memory <code>Registrar</code>; 0.6.8 brings clean refusals where Windows is still deleting a name (<code>NotWrittenCause::NameBusy</code>, <code>Error::PartlyApplied</code>), and measured flush sharing for ext4 and XFS. 0.7 adds no features: it settles the API for 1.0 (what the promise will cover is listed in <code>dev/api.txt</code>), and code written for 0.6 needs the changes in <a href="./docs/release/v0.7.0.md"><code>docs/release/v0.7.0.md</code></a>. 0.8.0 brings the call that says whether a copy is complete (<code>check_copy</code>; from 0.9 <code>verify_copy</code>, <code>store-io verify</code>). 0.9.0 makes the last breaking changes planned before 1.0, carries a log on after a restart in one call (<code>AppendRegion::recover</code>), finishes a file or store replaced as the power went on Windows, and says what a power cut may still leave there (<a href="./docs/release/v0.9.0.md"><code>docs/release/v0.9.0.md</code></a>). See the <a href="./dev/ROADMAP.md"><code>ROADMAP</code></a>.
    </blockquote>
</div>

<hr>
<br>

## What it is

store-io replaces [fsys](https://github.com/jamesgober/fsys-rs) as the only code in a database stack that touches files and devices. It is built for:

- **Write-ahead logs and commit layers**: small, sector-aligned, positioned writes at low queue depth, durable on completion on power-safe devices and with the minimum barrier cost on volatile-cache devices; exact receipts with out-of-order completion; raw, uninterpreted recovery reads.
- **Columnar and page stores**: large vectored writes, dependent writes across files and devices with at most one flush per device, release on compaction, and backup copies that share the store's blocks where the file system can (XFS, btrfs).
- **Buffer pools**: batched direct reads into caller-owned aligned frames, explicit cancellable prefetch, per-range errors.
- **Backup and replication shipping**: streaming direct-read copies with bounded memory.
- **Embedded deployments**: one portable container file, unprivileged, with zero idle wakeups.

## What it is not

- Not a general-purpose file manager. It does not replace `std::fs` for ordinary files.
- Not a log or a database. It has no frames, sequence numbers, payload checksums, commit windows or recovery policy: those belong to the caller.
- Not an async runtime. The core has none; async adapters live in separate crates.

## Design rules

- **Durability classes from evidence.** Power-safe, flush-required, unverified or unsafe, decided per path and per device. Operating-system cache toggles and vendor tables never promote a device.
- **Unforgeable receipts.** The position of a page write, write tickets and receipts are types of their own that only store-io makes. No other number stands in for one, and a barrier is never a silent no-op. An offset to read from is a plain number of bytes from the start of the region.
- **Fail-stop.** A failed write or flush poisons the device's barrier domain. A flush is never retried, and success is never reported after a failed one.
- **Opens never touch caller data.** A read-only open, a scan and a lock acquisition change nothing: no byte, size, timestamp or directory entry. A writable open writes the volume record (the next owner generation) and may heal one torn metadata write before it returns, so the container's bytes and modification time change; caller data is never modified.
- **No hidden latency.** No timers, no polling threads, no group-commit windows, no idle wakeups.
- **Measured, not claimed.** Every performance number names the device, durability class, filesystem, OS and kernel, and fsync status, and is measured against fio on the same box: gated, or published where its gate is not yet set.

<hr>
<br>

## Quick start

```rust
use store_io::{Store, StoreOptions};

// The first run creates the store (the device is probed; unsafe devices are refused).
let store = Store::create("data/orders", StoreOptions::default())?;
let wal = store.provision_append_region("wal", 256 << 20)?;

// Durable when this returns: one write, one flush.
let (pos, receipt) = wal.append_durable(b"order 1001: 3 widgets")?;
println!("durable through {} at class {}", receipt.durable_through(), receipt.class());

// Many records: packed into the device's own buffers, one write, one flush.
let mut batch = wal.batch();
batch.append(b"order 1002")?;
batch.append(b"order 1003")?;
let (start, receipt) = batch.commit()?;
```

Every later run opens it, walks the records there are and carries on after the last. store-io never guesses where they end: you say whether a record starts at a place, and how long it is ([the guide, section 7](./docs/GUIDE.md#7-recovery-read-only-open-scan-resume), has a whole such function, 12 lines):

```rust
use store_io::Store;

let store = Store::open("data/orders")?;
let wal = store.append_region("wal")?;
wal.recover(0, |at, bytes| my_log.record_at(at, bytes))?; // before the first append
```

## Documentation

| Document | What it covers |
|---|---|
| [`docs/GUIDE.md`](./docs/GUIDE.md) | A walk through store-io: receipts, regions, batches, many writers, small objects, recovery, the device report, errors, space, recycling, tuning. |
| [`docs/API.md`](./docs/API.md) | Every public item, grouped by purpose. |
| [`docs/DURABILITY.md`](./docs/DURABILITY.md) | The durability model: classes, evidence, trust, receipts, flush sharing, fail-stop. |
| [`docs/PLATFORMS.md`](./docs/PLATFORMS.md) | What store-io does on Windows, Linux and macOS, and the known limits of each. |
| [`docs/FORMAT.md`](./docs/FORMAT.md) | The on-disk formats: format 2 (made by 0.5 and later), format 1 (made by 0.4 and earlier, read-only from 0.5), and the export record (Part III). |
| [`CHANGELOG.md`](./CHANGELOG.md) | Every change. |

## Installation

```toml
[dependencies]
store-io = "0.9"
```

The `store-io` command-line tool (`store-io probe <dir>`, `store-io info <store>`, `store-io copy <old> <new>`, `store-io verify <old> <new>`, `store-io swap <copy> <store>`) is behind the `cli` feature. The feature `observe` counts and times what a store does (`Store::observe`); the feature `engine` exposes the generic engine crate, outside the 1.0 promise.

<hr>
<br>

## Contributing

See <a href="./dev/DIRECTIVES.md"><code>dev/DIRECTIVES.md</code></a> for engineering standards and the definition of done, and <a href="./REPS.md"><code>REPS.md</code></a> for the Rust Efficiency &amp; Performance Standards. Before a PR: `cargo fmt --all`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and `cargo test --workspace --all-features` must be clean.

<br>

<div id="license">
    <h2>License</h2>
    <p>Licensed under either of</p>
    <ul>
        <li><b>Apache License, Version 2.0</b>: <a href="./LICENSE-APACHE">LICENSE-APACHE</a></li>
        <li><b>MIT License</b>: <a href="./LICENSE-MIT">LICENSE-MIT</a></li>
    </ul>
    <p>at your option.</p>
</div>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>James Gober <me@jamesgober.com>.</strong></sup>
</div>
