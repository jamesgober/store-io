# store-io &mdash; Guide

> A walk through store-io from the first durable write to recovery after a crash. Every example uses the simple API in the `store-io` crate; the [API reference](./API.md) lists every item, and [docs.rs](https://docs.rs/store-io) has the rustdoc.

---

## Contents

1. [What a receipt proves](#1-what-a-receipt-proves)
2. [Your first durable append](#2-your-first-durable-append)
3. [Append regions and page regions](#3-append-regions-and-page-regions)
4. [Durable now, or batched](#4-durable-now-or-batched)
5. [Many writers](#5-many-writers)
6. [Small objects: slots and directory files](#6-small-objects-slots-and-directory-files)
7. [Recovery: read-only open, scan, resume](#7-recovery-read-only-open-scan-resume)
8. [The device report](#8-the-device-report)
9. [Errors, and what to do about each](#9-errors-and-what-to-do-about-each)
10. [Space: reservations and caps](#10-space-reservations-and-caps)
11. [Recycling and releasing regions](#11-recycling-and-releasing-regions)
12. [Tuning](#12-tuning)
13. [Many operations from one thread: the Submitter](#13-many-operations-from-one-thread-the-submitter)
14. [Stores made before 0.5](#14-stores-made-before-05)
15. [A damaged region table: the three ways out](#15-a-damaged-region-table-the-three-ways-out)
16. [Pointing at durable bytes: dependent writes](#16-pointing-at-durable-bytes-dependent-writes)
17. [Durable together across devices: StoreSet](#17-durable-together-across-devices-storeset)
18. [Shadow paging: transactions on pages](#18-shadow-paging-transactions-on-pages)
19. [Background work: pacing, read streams, export and import](#19-background-work-pacing-read-streams-export-and-import)

---

## 1. What a receipt proves

store-io's one promise is the **receipt**. A `DurableReceipt` exists only once the bytes it covers are durable on the device, under that device's fault model, at the durability class it names:

| Class | Meaning | How a write becomes durable |
|---|---|---|
| `PowerSafe` | The device keeps its write cache through power loss, shown by its own evidence or by a power-cut certificate on store-io's own list (none yet). | At completion. A barrier issues no flush. |
| `FlushRequired` | The device has a volatile write cache and honours flushes. | A device flush, shared between concurrent writers. |
| `Unverified` | The evidence is incomplete (a virtual disk, an unreadable stack). | Refused unless you attest or override. |
| `Unsafe` | The stack is known to drop or fake durability (`nobarrier`, tmpfs, network or FUSE file systems). | Refused unless you override. |

A receipt also carries a **label** saying why the class is trusted: `Evidence`, `Certified` (the exact drive passed store-io's power-cut test; none has yet), `Attested` or `Overridden`. An overridden receipt proves only that store-io issued the most conservative primitive it had; treat it accordingly.

Receipts cannot be forged. Positions (`RegionPos`, where a page write goes), write tickets (`WriteTicket`) and receipts have no public constructors, so no other number can stand in for one, and a barrier can never be skipped by accident. An offset to read from is a plain number of bytes from the start of the region. `receipt.covers(&ticket)` tells you exactly whether a receipt proves a given write durable.

---

## 2. Your first durable append

```rust
use store_io::{Store, StoreOptions};

// First run: create. The device is probed, and unsafe or unverified devices
// are refused with an error that says why.
let store = Store::create("data/orders", StoreOptions::default())?;

// Regions are provisioned once, with their full size up front: provisioning
// writes and verifies every block, so later writes never allocate.
let wal = store.provision_append_region("wal", 256 << 20)?;

// Durable when this returns.
let (pos, receipt) = wal.append_durable(b"order 1001: 3 widgets")?;
assert!(receipt.durable_through() > pos.offset());
```

Every later run opens instead of creating; opening never creates anything:

```rust
let store = Store::open("data/orders")?;
let wal = store.append_region("wal")?;
```

A store is one container file (`store.sio`) in a directory of its own. Only one handle can open a store for writing at a time, in this process or another; a second writable open, or a read-only open beside a writer, fails with `Error::Locked`.

---

## 3. Append regions and page regions

**Append regions** are for logs. store-io chooses each append's position from an atomic tail, so appends from many threads never overlap, and a written block is never written again, so a torn later write can never damage an earlier receipt.

- `append(&data)` accepts any length of at least one byte. The append starts on a block boundary and is zero-padded to the next one; the padding is not your data.
- Data larger than `max_io` (1 MiB by default) is written in pieces, several in flight together.

**Page regions** are for blocks you address yourself and overwrite in place:

```rust
let pages = store.provision_page_region("pages", 1 << 30)?;
let bs = pages.block_size() as usize;          // 4096 on most devices
let at = pages.pos(8 * bs as u64)?;            // checked: aligned and in bounds
pages.write_durable(at, &page_bytes)?;         // whole blocks only
pages.read(at, &mut buf)?;
```

**Do not write 4096 into your code.** A store takes its block size from the device when it is created and keeps it: 4 KiB on most devices, more on one that asks for it (8 KiB, for example), 64 KiB at most. A page write that is not made of whole blocks fails with `NotWritten(Misaligned)` before anything is written. Ask the region, as above; `store.report()` says it too.

A position belongs to one region and one generation of it: passing it to another region, or after a recycle, fails before any I/O.

---

**Which kind checks its bytes?** On every system and every drive:

| Kind | store-io checks what it reads back | An old, foreign or damaged page there |
|---|---|---|
| Append region, page region, a file of a `Directory` | no | is returned as it is: finding it is up to you |
| Slot ([section 6](#6-small-objects-slots-and-directory-files)) | yes | is never returned if damaged or foreign; the version before the last is, where the last one is lost, and `may_be_older()` says so where the damage shows |
| Shadow region ([section 18](#18-shadow-paging-transactions-on-pages)) | yes, each page against the checksum its parent holds | is an error, also when the page is right in itself but older or from another place; after a reopen the version before may be served instead, and `rollback()` says so |

So for pages, choose a shadow region if you want them checked. In the kinds of the first row, give each record or page a checksum of your own that also covers what makes it the current one: its place, and a number that grows with each write. A checksum of the bytes alone passes an old page. Such a page need not come from a mistake of yours: in some states a power cut may leave on NTFS, another file was written over a container ([platforms](./PLATFORMS.md#3-windows), limitations), and a page region could have returned that file's bytes as yours.

## 4. Durable now, or batched

There are three ways to make writes durable. Each costs exactly what it says:

```rust
// One durable write: one write, one flush (no flush on a power-safe device,
// unless the region forces data sync: `set_force_data_sync`).
let (pos, receipt) = wal.append_durable(&record)?;

// Several writes, one barrier: N writes, one flush.
let t1 = wal.append(&a)?;
let t2 = wal.append(&b)?;
let receipt = wal.sync_through(&t2)?;    // append regions are a prefix: covers t1 too

// A batch: records packed back to back, the fewest writes, one flush.
let mut batch = wal.batch();
let a_at = batch.append(&a)?;            // where `a` lies in the batch
let b_at = batch.append_with(64, |buf| encode_into(buf))?;  // encode in place, no copy
let (start, receipt) = batch.commit()?;
let a_pos = start.record(a_at);          // where `a` landed in the region
```

A batch is the cheapest way to write many small records: 100 records of 64 bytes are one 8 KiB write and one flush. `append_with` hands you a zeroed slice inside the very buffer the device will read, so encoding there costs no copy. A batch keeps its buffer list between commits and makes no allocation after the first.

Page batches work the same way for page regions: `pages.batch()`, then `write` or `write_with` per page, then one `commit`. Writes in one batch must not overlap; the batch checks this before any I/O.

When the small records come from many callers rather than one, a **combining region** packs them for you:

```rust
let log = wal.combining()?;              // claims the region; clone the handle freely
let p = log.append(&record)?;            // copied into the shared tail: no I/O yet
let receipt = log.sync_through(&p)?;     // writes the tail if needed, then one barrier
```

Every caller's records go back to back into one tail in memory, written as one append when the next record does not fit, at `flush_through` or `sync_through`, and when the last handle drops: a thousand 64-byte records and one `sync_through` are one 64 KiB write and one flush. Each caller gets its own ticket or receipt, whoever wrote the tail. While the region is claimed, every other append to it (and `resume_at`, `recycle`, `release`) is refused `InvalidOptions`.

Two things to plan for. A record not yet written is lost on a process crash, not only on a power loss (a completed ordinary append survives a process crash). And after each tail write the next record starts at the next block boundary, the rest of the last block zeros, so a scan over the region must treat zeros as "skip to the next block": give records a non-zero length prefix or marker.

Neither layer has a timer or a "group-commit window": nothing waits for company. A lone durable write never pays for a batch it is not in.

---

## 5. Many writers

Handles are cheap to clone and safe to share: give each thread a clone of `wal`. When several threads ask for durability at once, they **share flushes**:

- The first barrier to find no flush running issues one and becomes the leader.
- Every barrier that arrives while that flush runs waits for it if the flush covers its writes, or for the next one if it does not.
- A flush covers exactly the writes that completed before it was issued, so no receipt ever claims a write the flush could not have covered.

Durable throughput therefore rises with the number of writers, with no timer and no tuning. `store.domain_stats()` shows how many flushes were issued and how many barriers joined one.

---

## 6. Small objects: slots and directory files

A **slot** holds a small object (a manifest, a superblock) inside the store. After any crash it reads back as exactly the old version or exactly the new one:

```rust
let manifest = store.provision_slot("manifest")?;   // payload up to manifest.capacity() bytes
manifest.commit(&encoded)?;                           // one block write, one flush
let current: Option<Vec<u8>> = manifest.read()?;
```

After a crash or damage the slot may hold an older version than the last one you committed, and `manifest.may_be_older()` says when that is possible: its other copy does not read, and nothing shows that it was the older one. A power cut during a commit that never returned looks the same as damage to one that did. So keep a version number of your own in the object, and compare it with what your own records say was committed. Two losses no byte shows: a commit whose block never reached the medium, the two versions before it still whole; and a slot's very first commit whose block reads back as zeros, the same as a slot never committed.

A **directory** holds small objects as ordinary files, for formats other tools must read (a `CURRENT` pointer, a configuration):

```rust
use store_io::{Directory, DirectoryOptions};

let opts = DirectoryOptions::default().with_create(true); // made if absent
let meta = Directory::open_with("data/meta", opts)?;
meta.replace("CURRENT", b"MANIFEST-000042")?;
let current = meta.read("CURRENT")?;
```

`replace` writes a temporary file in the same directory, sets its exact length, flushes it, renames it over the target and flushes the directory. It reports success only after all of that. (On Windows a crash can leave the new file under another name alone, such as `CURRENT.sio9pvx`, for NTFS renames over a file in two steps: opening the `Directory` gives it its name, and `read` finds it before that. So open the directory with store-io before you list its files after a crash.) If anything fails from the rename on, the directory may name either version, so the call returns `DurabilityUnknown` and the handle refuses further changes. Two failures are known to change nothing, on a local NTFS or ReFS volume. A read-only file is refused with `NotWritten(AccessDenied)`, by `remove` too: calling again does not help until it is allowed. And another program can have the file open without sharing deletes (some backup and scanning tools), and a removed file's name stays until the remover's handle closes, and a `replace` there fails `NotWritten(NameBusy)`, the temporary file removed (as far as other programs let it be) and the handle still usable (call again); a `remove` answers the same for a file held open, and `NotFound` for one already being removed; on Linux and macOS a rename over a name just removed makes it again. `open` tries a directory flush first: if the directory cannot be flushed, every `replace` and `remove` is refused (`Unsupported(DirectoryFlush)`, or `Io` for another failure) before anything is written, since the change could never be made durable. A failed length update after the writes poisons the handle, as a failed write does. Objects are small: a handle writes and reads at most `max_object()` bytes, 16 MiB by default (`DirectoryOptions::with_max_object` changes it), and refuses a larger `replace` before writing and a longer file in `read` before allocating, since a damaged or sparse file's length is no reason to ask for memory. One replace runs at a time in a directory, across handles and processes (it locks the directory's `.sio-lock` file): another fails `Locked` with nothing written, and the caller retries. Object names that could resolve to another file on some platform are refused, in `replace`, `read` and `remove` alike: longer than 247 bytes, ending in `.` or a space, shaped like a Windows short name (`NAME~1`), a Windows device name (`NUL`, `COM1`), or the directory's own: `.sio-lock`, `*.sio-tmp`, and the name a new file has before the rename on Windows (`CURRENT.sio9pvx`: [durability](./DURABILITY.md)) (compared as a case-insensitive file system compares names: case folded, characters a file system may take for ASCII folded to it, such as `ı`, `ſ`, fullwidth `．` (U+FF01 to U+FF5E), the one dot leader U+2024, the small full stop U+FE52 and the small hyphen-minus U+FE63, ignorable code points dropped; other compatibility forms that only NFKC maps to ASCII are not caught).

**Many files at once.** A change that touches several files (a new table file and the manifest naming it, a set of configuration files) can use `replace_batch`, which pays one directory flush for the whole batch instead of one per file:

```rust
// The files the pointer will name, together.
meta.replace_batch(&[("MANIFEST-000043", &manifest), ("OPTIONS-000043", &options)])?;
// Then the pointer, on its own, once the batch is durable.
meta.replace("CURRENT", b"MANIFEST-000043")?;
```

Every new file is written and flushed first, then every rename runs in the batch's order, then the directory is flushed once. The batch is **not atomic across files**: each file ends whole, old or new, but after a crash any subset of the renames may be there. The renames become durable only with that one flush at the end, so their order does not survive a crash: putting the pointer last in the batch does not make it a commit point. When files must change together, batch the files the pointer names, and replace the pointer (`CURRENT`) with its own `replace` after the batch returns `Ok`; have your recovery trust only what the pointer names. A failure reports a `BatchError` whose `renamed` counts the files already renamed, in batch order. A failed write, length update or flush of a new file, and any failure from the first rename on, poison the handle, as with `replace`, except a rename over a name another handle holds, or a read-only one, on a local NTFS or ReFS volume, which changed nothing: `NotWritten` with `NameBusy` or `AccessDenied` if no file was renamed yet, else `PartlyApplied { done, .. }`, the first `done` files new and durable, the rest old, every temporary file removed (as far as other programs let it be), the handle usable. A name given twice is refused before anything is written, compared with case folded, non-ASCII case included (`Ä` and `ä`, `ς` and `σ`; `ß` and `ss` too, even on a case-sensitive file system); two spellings of one name under Unicode normalization (`é` as one code point or two) are not detected. Batch when the files belong to one logical change; a batch holds the directory's lock until it ends, and on Windows one open file per item (Linux and macOS close each new file once it is flushed).

**Reads keep files open.** `read` keeps up to `open_budget` files open (64 by default, `DirectoryOptions::with_open_budget` changes it), closing the least recently used, so reading the same files again costs no open. The cache sees only changes made through the same handle: a `replace`, `replace_batch` or `remove` there drops the handle of every name that may be the same file (equal with case folded, every non-ASCII name, and, for a non-ASCII name, every name, since file systems fold non-ASCII case, normalization and compatibility forms such as fullwidth `ａ` differently), and a read racing the change never keeps the old file's handle. A cached read makes no lookup by name, so a file replaced by another handle or process keeps reading as the version this handle opened until you call `forget(name)`. A read in flight always finishes on the file it opened, whole, even if the cache lets its handle go meanwhile. ReFS and exFAT are the exception: a file that is deleted or replaced cannot be opened again there, which a read may need even for a file this handle keeps open. A read racing a `remove` can then fail with `Io` (Windows error 2) instead of `NotFound` (seen in CI), and on ReFS a read after another handle or process replaced the file can fail so until you call `forget(name)`. No wrong bytes are returned. On Windows file systems without POSIX rename semantics (FAT, some network shares), a rename over a file still open fails, so a replace made while the file is open elsewhere (a read of the same name in flight on another thread, or another handle's cache) can fail there and poison the handle (this handle closes its own cached file before renaming); NTFS is not affected, nor is ReFS on Windows Server 2025; ReFS on Windows Server 2022 has no such rename: there the replace is refused as `NotWritten(AccessDenied)`, nothing is changed, the handle stays usable, and the call works once the file is closed (both tried in CI).

---

## 7. Recovery: read-only open, scan, resume

store-io never decides what you keep after a crash; it gives you the bytes and gets out of the way.

**Inspect without changing anything.** A read-only open modifies nothing on disk and needs no write rights at all, so it works on a read-only mount or a write-protected backup copy. It takes the shared form of the store's ownership lock: several readers can inspect one store at once, no writer can be mid-write while you read, and a writer cannot open the store until the last reader drops it:

```rust
let store = Store::open_readonly("data/orders")?;
```

**Carry on after your last record.** After a reopen an append region refuses appends until you say where your data ends (`NotPositioned`): store-io does not know your records and never guesses. `recover` walks them and carries on after the last one. You write one function: does a record start here, and how long is it?

```rust
let store = Store::open("data/orders")?;
let wal = store.append_region("wal")?;
let mut last = wal.generation().get() as u32; // the checksum before the first record
let next = wal.recover(0, |_at, bytes| {
    // This log's records: [checksum: 4][length: 4][payload], the length of it all,
    // at most LONGEST, the checksum over all that follows it.
    let length = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?) as usize;
    if length > LONGEST {
        return None; // past the end the bytes can be anything
    }
    let Some(record) = bytes.get(..length) else {
        return Some(length); // longer than these bytes: asked again with all of it
    };
    let sum = u32::from_le_bytes(record.get(..4)?.try_into().ok()?);
    if sum != checksum(last, record.get(4..)?) {
        return None; // no record of this log starts here
    }
    last = sum;
    replay(record.get(8..)?);
    Some(length)
})?;
println!("the next append starts at {next}");
```

- **It passes over a half-written record.** Your records lie back to back within one append or batch, and a new append always starts a new block. A crash can leave a cut record in the middle of a block, with the records of the next run behind it. A walk of your own that stops at the cut one loses those.
- **It can start later than 0**, at a checkpoint: where an append or a batch started, never at any other block, and with `last` the checksum of the record before it, which you kept with the offset. A first record that is not recognised makes the start itself the end, and the next append goes over what is there.
- **It never takes unreadable bytes for the end.** If the device cannot read where a record may lie, the call is `Corruption(MediaError)` with the range, and the region stays unpositioned. Decide with a scan (below).
- **Nothing is overwritten before your next append.** A record that was acknowledged and got damaged later looks like the end. If you keep a position you know to be durable elsewhere (a checkpoint in a slot), compare it with `next` before you append.
- **It refuses a log that may be an older one**, `NotWritten(MayBeOlder)`, and so do appends, `resume_at`, `grow`, and a copy or an export of the store. After a recycle the log starts again at 0, and only the region's header says so. If the newest copy of that header is damaged, the open has the one before it: the log looks empty, or holds what was there before, and the next append would go over acknowledged records that are whole. `wal.may_be_older()` and the open's report (`lost_header_writes`) say it too. Do this:
  1. Walk the region with `scan` from 0, `last` starting at `wal.generation().get() as u32 + 1`: the newer generation's records.
  2. If there are any, they are your log. Take what you need from them, make it durable elsewhere, then `wal.recycle()`. Ask the new handle `may_be_older()` too: if it still says yes, the system refused the second of the two header writes, and calling `recycle()` on it again finishes it.
  3. If there are none, nothing was written since, or what the damaged copy held was a growth that did not finish: `wal.accept_older()`, then `recover` as usual. (The lost header of a growth that did finish makes the region unavailable instead, and there is no handle: [section 15](#15-a-damaged-region-table-the-three-ways-out).)

  An ordinary power cut does not lead here, unless the region grew into new space 20 times or more and the drive wrote the header's block in part. A page region says the same (`pages.may_be_older()`) and refuses every write until you decide: look for pages marked with the next generation.
- **Three losses it cannot see.** A header write that the drive never made though it said so. A region's very first recycle whose block reads back as zeros. And, after a crash, damage to the newest copy of a page of the region table: a log that grew is short again, its records past the old size out of reach, or a region made since is missing, and `may_be_older()` says no. Only that one open's report shows it, in `metadata.damaged_slots` (`InFlight`) and `healed`: an open for writing repairs the page, and the report after the next one is clean. A table write that the power cut short looks the same. If `damaged_slots` is not empty, compare the names and sizes of your regions with your own records before you write.

**What your records must carry.** store-io does not frame your bytes:

- **Their length, and a checksum** that a block of zeros does not pass. The rest of an append's last block is zeros; the unwritten part of a region reads as zeros, or as a keyed incompressible pattern if `StoreOptions::keyed_fill` is set.
- **The checksum taken over the one before it too**, as above, starting from the region's generation. After a crash, records that were on their way can lie past the end, whole, even where one before them is missing. A checksum of the record alone lets them back in, out of order. The generation keeps out what a recycled region held before (section 11).
- **Something new at the start of each run**: after a reopen, begin with a record that holds a random number or the time. Else, if you write again the same bytes that were lost, a record behind them that you were never told of fits the chain again and comes back.

**When you may say that a record is safe.** Only when everything before it is durable too: the walk ends at the first record that is missing, and one behind it is lost. `append_durable`, `sync_through` and a batch's commit see to it. A `Submitter` can give one append's receipt while an earlier append is still on its way: the record is safe once a receipt whose `is_prefix()` is true has a `durable_through()` at or past the record's end. If none comes (a `Submitter::barrier` gives none), collect the completions and call `sync_through`.

**Look at every byte yourself.** A scan hands you a region's bytes in order, keeping several large direct reads in flight. It works on a read-only store, and it never stops at bad data: a range the device cannot read is narrowed down to the failing sectors (512 bytes on most drives, even inside a 4 KiB store block), reported as `Unreadable`, and skipped. Every other byte is still delivered. A plain `read` that hits a bad sector fails with `Corruption(MediaError)` naming the same exact range.

```rust
use std::ops::ControlFlow;
use store_io::ScanItem;

let wal = store.append_region("wal")?;
let mut end_of_valid = 0;
wal.scan(0, |item| match item {
    ScanItem::Data { offset, bytes } => {
        match my_log.parse(offset, bytes) {     // your framing, your checksums
            Parsed::More(end) => { end_of_valid = end; ControlFlow::Continue(()) }
            Parsed::End => ControlFlow::Break(()),
        }
    }
    ScanItem::Unreadable { start, end, .. } => {
        my_log.note_hole(start, end);           // your policy: stop, or skip
        ControlFlow::Continue(())
    }
})?;
```

To append after what a scan found, on a store open for writing, say where it ends:

```rust
let store = Store::open("data/orders")?;
let wal = store.append_region("wal")?;
wal.resume_at(end_of_valid)?;      // the next append starts at the next block boundary
```

A writable open first flushes everything a previous, dead owner left in the device cache, so whatever you find afterwards is durable.

---

## 8. The device report

```rust
println!("{}", store.report());
```

The report shows the evidence store-io read (device model and firmware, bus, write cache, FUA, power-loss protection, file system, mount options, storage stack, hypervisor), the class decided from it, the reasons, and what could not be read. The command-line tool shows the same for any directory:

```text
cargo install store-io --features cli
store-io probe /var/lib/mydb
store-io info  /var/lib/mydb/orders
store-io copy  /var/lib/mydb/orders /var/lib/mydb/orders-2
```

To store a report, or to have a program read it, take it as JSON: `store.report().to_json()`, or `store-io probe --json /var/lib/mydb`. Its keys and words do not change between versions; they are listed in [API, The report as JSON](API.md#the-report-as-json). Serial numbers, paths and region names are left out and named under `withheld`, so that such a report can be passed on; `to_json_with_names()` and `--names` put them in.

When a device is refused, you have two ways forward, each recorded in every receipt's label:

- **Attestation** (`Trust::attestation`): your operator vouches for this stack, lifting `Unverified` to `FlushRequired`.
- **Override** (`Trust::override_refusal`): proceed anyway on an unverified or unsafe device. Receipts are labelled `Overridden` and prove only that the most conservative primitive was issued.

```rust
use store_io::{StoreOptions, Trust};

let opts = StoreOptions::default()
    .with_trust(Trust::default().with_override_refusal(true));
```

Use an override for development on virtual machines, CI runners and laptops, never for data you cannot lose.

**Keep a store out of a synced folder.** A cloud program that keeps a folder in step with a server may take a file's content off the drive, put another machine's version in its place, or copy it while it is being written. On Windows store-io asks the system whether the store's folder is synced. No new store is made in one (`NotWritten`, cause `SyncedFolder`); of the call at most the folder it made and a `store.sio.copy-lock` stay. A store that is there already still opens, and its report and `store-io probe` warn (reason `SyncedFolder`): receipts say what the drive did, and nothing about what the program does to the file afterwards. Take such a store out: close it, and `copy_store` it to another folder. `Trust::with_synced_folders` changes the rule: `SyncedFolders::Refuse` opens nothing for writing there, a `Directory` neither, and swaps no copy in, and `SyncedFolders::Allow` makes new stores too. Only programs that tell Windows are found, and on Linux and macOS nobody is asked: the report's line `sync program` says `none found` or `not known`. Where the answer is `not known`, a new store is made. It is asked when a store is opened: a folder put under sync while a store is open is refused at the next open.

Do not copy the container of an open store with other tools either. Such a copy can hold parts from different moments, and an open does not notice it: a region made meanwhile may be missing, and an append or page region may hold old and new bytes. Such a copy looks like a store after a crash: of 41 put together in a test from two moments of one open, a comparison of the numbers the store keeps in its metadata found none. (A slot and a shadow region give one whole version or an error.) Close the store first, or use `export`; `copy_store` copies a closed store (section 14).

**A `PowerSafe` drive is asked again.** Such a drive keeps its cache through a power cut with capacitors, and those can fail while a store is open. The store has the drive's health read again as it writes. When the backup has failed, writes fail with an error that names `Reason::BackupFailed`: `Poisoned` in its `first.reason`, `DurabilityUnknown` in its `ctx.reason()`. Reads go on. Then copy or export the store to another drive, before anything cuts the power. To ask yourself, say from a monitor:

```rust
use store_io::HealthState;

let health = store.health();
if health.state == HealthState::BackupFailed {
    // What each append region holds up to here was durable while the backup worked.
    for region in &health.durable {
        println!("region {:?}: safe through {}", region.region, region.end);
    }
}
```

[Durability](./DURABILITY.md), section 11, says what this covers and what it does not.

**Shared blocks.** A reflink copy of a store (`cp --reflink`, a backup tool's clone) shares the container's blocks with the copy, and an overwrite of a shared block allocates a new one: it is not durable the moment the write completes, even on a power-safe device. A writable open reads the container's extent map where the file system can share blocks (XFS on Linux) and reports it as `StoreReport::shared()`; sharing found, or a map it cannot read whole, opens the store at `FlushRequired` at most. `Store::unshare` gives the container blocks of its own (it allocates, so it can run out of space; a piece it unshares has its holes allocated too, and where the map cannot be read that is every piece), and the next open decides the class again:

```rust
use store_io::SharedExtents;

if store.report().shared() == SharedExtents::Yes {
    let done = store.unshare()?;
    if done.shared_after == SharedExtents::No {
        // Reopen to run at the device's own class again.
    }
}
```

A clone made while the store is open is not seen until the next open. A map that cannot be read stays `Unknown` after an unshare, so that store stays `FlushRequired`. On Windows the map is not read yet (a ReFS store reports `Unknown`) and `unshare` returns `Unsupported`. `copy_store` with `CopyOptions::share` (section 14) makes such a copy of a closed store on purpose.

---

## 9. Errors, and what to do about each

Every error carries the operation, the region and byte range where known, and the raw OS code.

| Error | What happened | What to do |
|---|---|---|
| `NotWritten { cause }` | Refused before any target changed: before reaching the device, or after writing only the library's own scratch files (a `Directory` change's temporary files), removed again. | Fix the cause (alignment, bounds, size, name, read-only, `NotPositioned`, a busy name, refused access) and retry: the retry is safe. |
| `PartlyApplied { done, cause }` | A batch stopped partway: the first `done` changes made and durable, the next refused for `cause` before it changed anything, no later one tried; this call poisoned nothing. Today only `Directory::replace_batch` at a name another handle holds, or it refuses access to (Windows). | Free the name, or allow the access, then retry the items from `done` on. |
| `DurabilityUnknown` | A write or flush failed after submission; the bytes may or may not be durable. The device's barrier domain is now poisoned. From `Store::open` (`op` `FlushAll`, `Probe` or `SyncDir`): a dead owner's writes, or the container's name, could not be made durable, and no store was opened. From a copy or an import: the new store may or may not be in place. | Stop writing. Drop the store, reopen, and recover with a scan. After a failed open: fix the device and open again; the store's own state is checked at the next open. After a copy or an import: keep the source and copy again into another, empty directory ([section 14](#14-stores-made-before-05)). |
| `Poisoned` | An earlier failure poisoned the domain; no later write or flush succeeds. What a durable append, a batch or a barrier had written when it returned this may or may not be durable: do not take it as never written. On Linux with io_uring, a page that the system had no memory for at first may even be written after the failure; its call returns this error too. Reads still work. | Same as above. |
| `NotWritten(NotOffered)` | Windows, a local volume: its file system says that it cannot rename or remove a file, so a `Directory` change was refused. Nothing changed. | Keep the directory on another file system: a retry will not help. |
| `NoSpace { tag }` | Creating a store, a reservation, provisioning, growth, a copy, its check or its swap into place, an export, an import, `unshare`, `probe` or a `Directory` change ran out of space, quota or a cap. Nothing was poisoned. | Free space, raise the cap, or release regions. |
| `Corruption` | store-io's own metadata or the media is damaged. A region lookup returns it, naming the region, when the region exists but open could not use it (`store.unavailable_regions()` says why). | Recover from a replica or backup; scan what remains. Never treat it as "no data yet". |
| `UnsafeDevice`, `Unverified` | The device was refused at open. | Use another device, or attest or override (section 8). |
| `Locked` | Another handle (in this or another process) holds the store, or another handle or process is replacing in the directory. | Wait for it and retry, or stop it. |
| `NotFound`, `AlreadyExists` | A store, region or slot lookup. `NotFound` means no region of that kind has the name; one of another kind may hold it. | Create, or open. From a copy or an import, `AlreadyExists` never means the target is a copy of the source: do not delete either, copy into another directory ([section 14](#14-stores-made-before-05)). |
| `Unsupported` | The platform cannot do this; or (`FormatVersion`) the store or the export is of a newer format, or of format 1 (made before 0.5) and opened for writing. | See the platform notes; for a format-1 store, section 14. |
| `Io` | A setup or metadata call failed; durable data is unaffected. | Check the raw code. |

A failed flush is never retried, and success is never reported after one. This is deliberate: on Linux a failed `fsync` can drop the dirty data and then let the next `fsync` "succeed" with nothing left to write.

---

## 10. Space: reservations and caps

Provisioning writes every block of a region up front, so writes into a ready region never allocate and never fail for lack of space. The one exception is a block shared with another file (a copy made with `CopyOptions::share`, or a container cloned by another tool; the report shows `shared blocks Yes`, section 8): a write there allocates a block of its own, so on a full device it fails with `DurabilityUnknown` (`ENOSPC`) and poisons the store. `store.unshare()` gives every shared block its own while there is room. To make provisioning itself safe from a filling disk, reserve first:

```rust
let mut r = store.reserve_for(TENANT_42, 1 << 30)?; // checks the tag's cap; grows the container now
let wal = r.provision_append_region("t42-wal", 256 << 20)?;  // cannot run out of space
```

- With the space reserved, a full file system or quota surfaces in `reserve` alone, as `NoSpace { tag }` (shared blocks aside); nothing is ever poisoned by it.
- Whatever is left of a reservation returns when it is dropped.
- `store.set_cap(tag, Some(bytes))` limits a tag's regions and reservations together; tags are opaque numbers you choose (a tenant, a class).
- `store.space()` reports the container, ready and released regions, outstanding reservations, and usage per tag. Tags are recorded with each region, so usage is right after a reopen.

---

## 11. Recycling and releasing regions

These run only when you call them; store-io never reclaims space on its own.

- **Recycle** keeps a region's blocks and starts a new generation: `let wal = wal.recycle()?;`.
  - It waits for every operation in flight on the region, writes the next generation into the region's header, and makes it durable. Nothing else is written, so the old bytes are still on disk.
  - Put `wal.generation()` into your records to tell old from new after a crash.
  - Every handle, ticket and position of the old generation is refused from then on.
- **Release** gives a region's space back: `pages.release()?;`.
  - Its entry leaves the region table first, then its header is marked released, then the space is deallocated.
  - A later region of the same size reuses the space after refilling it, so released bytes never come back.

---

## 12. Tuning

`StoreOptions` holds every choice, and every durability-affecting one appears in the report:

| Option | Default | Effect |
|---|---|---|
| `block_size` | device's | Minimum block size; the device may require more. |
| `max_io` | 1 MiB | Largest single I/O of the blocking calls, and the batch buffer size. |
| `max_write` | 4 MiB | Largest single submitter operation: one buffer, one OS write or read (rounded up to a power of two, at most 1 GiB). |
| `large_buffers` | 8 | Pool buffers of `max_write` bytes (0: the submitter's largest operation is `max_io`; at most 16,777,215). |
| `buffers_per_class` | 64 | Pooled buffers per size class (at most 16,777,215); bounds how much a batch can stage. |
| `queues` | CPU count | I/O queues shared by blocking calls. |
| `queue_depth` | 64 | Operations in flight per queue. |
| `submit_pool_threads` | CPU count, at most 32 | Linux synchronous tier: worker threads that run a page batch's writes and a large read's pieces concurrently, started by the first such call; one pool per platform, sized by the first store on it (each simple-API store has its own). At the default, an export on a RAM-backed device runs its reads and its sink's writes on one pool for the whole process. A single write or read never uses them. |
| `append_window` | 16 MiB | Bytes an append may run ahead of the oldest incomplete one on its region. |
| `keyed_fill` | off | Fill new regions with an incompressible pattern instead of zeros (thin, deduplicating or compressing storage). |
| `log2_table_slot` | 14 | Region-table page size: 16 KiB holds 169 regions (the table holds 65,536 by default). |
| `register_file` | on | Linux io_uring: register a read-only twin of the container with each submitter's ring as a direct descriptor, so its reads skip the kernel's per-operation file lookup (writes stay on the store's own descriptor, D-107). |
| `linux_tier` | `Auto` | Linux only: `Auto` uses io_uring where the kernel accepts store-io's rings, else the synchronous tier; `Uring` requires io_uring; `Sync` never uses it. `store.report().io` names the interface chosen and why ([PLATFORMS](PLATFORMS.md#the-io-queue)). |
| `background_io`, `background_unpaced`, `background_pacing`, `commit_quiet`, `background_autotune`, `background_depth_max` | 256 KiB, 16, on, 5 s, off, 8 | How background work (scans, read streams, export, import, copies) is split and paced against commits on the same device ([section 19](#19-background-work-pacing-read-streams-export-and-import)). |

A per-thread submitter with owned buffers and completion tags, for full asynchronous control, is `Store::submitter` ([section 13](#13-many-operations-from-one-thread-the-submitter)).

**NUMA placement.** On a machine with several NUMA nodes (two-socket servers, some large single-socket parts), every byte a commit moves is copied through the store's buffer pool, and a pool on the far node sends that traffic across the link between nodes. `StoreOptions::default().with_numa(NumaPolicy::DeviceNode)` puts the pool on the node the device reports, before anything touches it, and restricts the store's flush thread to that node's CPUs:

```rust
use store_io::{NumaPolicy, Store, StoreOptions};

let opts = StoreOptions::default().with_numa(NumaPolicy::DeviceNode);
let store = Store::open_with("data/orders", opts)?;
println!("{}", store.report()); // "numa  pool node 1, flush thread node 1"
```

Buffer placement is the part that matters: barriers are led by your own threads, not the store's, so pin the threads that write to the same node yourself (`taskset`, `numactl --cpunodebind`, or your runtime's affinity setting). Placement never changes bytes or durability, and never fails the open: a device that reports no node (one-node machines and most virtual disks), a node the system refuses, or a platform that cannot place (macOS) is reported in `report().numa`, and the store runs as without. On a one-node machine it binds to the only node, which changes nothing (a device there that reports node 0 is reported `Placed { node: 0 }`). On Linux the pool prefers the node and takes pages from another only when it has none free (never the OOM killer for want of one node's memory).

**Memory registration.** A layer that registers memory with a device (an RDMA adapter, a GPU) can give the store a `Registrar` through `StoreOptions::registrar`: it hears every range the store's buffers can come from, once, before any buffer is used, and the same range again before it is unmapped, which happens when the last buffer taken from it drops, so possibly on your own thread after the store has closed. Neither call can fail, panic or call back into the store; keep a failed registration's fallback in the registrar.

---

## 13. Many operations from one thread: the Submitter

The blocking calls finish one operation before they return. A `Submitter` keeps many in flight from one thread and never blocks on submission. Use it when one thread drives the I/O: a log writer, a page cache flusher, a compaction loop.

```rust
use store_io::submit::{Done, SubmitterConfig, WriteMode};

const DEPTH: usize = 32;
let mut sub = store.submitter(SubmitterConfig::default().with_depth(DEPTH as u32))?;
let mut todo = dirty_pages.iter().enumerate();
let mut in_flight = 0;
loop {
    // Keep at most DEPTH in flight: one more is refused (`QueueFull`).
    while in_flight < DEPTH {
        let Some((tag, page)) = todo.next() else { break };
        let mut buf = sub.take_buf(page.bytes.len())?; // whole blocks, from the pool
        buf.as_mut_slice().copy_from_slice(&page.bytes);
        // On refusal (`Rejected`), the error and the buffer come back.
        sub.write(&pages, page.pos, buf, WriteMode::Durable, tag as u64)
            .map_err(|r| r.error)?;
        in_flight += 1;
    }
    if in_flight == 0 {
        break;
    }
    for c in sub.wait(1)? {
        in_flight -= 1;
        match c.outcome? {
            Done::Written(w) => record(c.tag, w.receipt), // durable: a receipt
            other => unreachable!("{other:?}"),
        }
    }
}
```

If an error returns early, dropping the submitter waits for the writes still in flight.

- **Submitting.**
  - `append`, `write`, `read_append` and `read_page` take a buffer from `take_buf` and a tag you choose.
  - An append's position is returned at once.
  - A full submitter refuses the operation (`NotWritten(QueueFull)`) and gives the buffer back.
- **Completions.**
  - `reap()` hands back what has finished, without blocking; `wait(n)` blocks for at least `n`.
  - Each completion carries its tag, its buffer, and the outcome. A write's outcome is a `WriteTicket`, plus a `DurableReceipt` with `WriteMode::Durable`, and only after every byte transferred. A read's outcome is the length read.
  - Another thread can end a `wait` with `sub.waker()`.
- **The blocking calls' rules hold per operation.**
  - A write that fails after it was issued is `DurabilityUnknown`, and the store is poisoned.
  - An append counts as written only once its completion is collected. Reap your own appends before you `sync_through`, recycle or release that region from the same thread, or the thread waits for itself.
- **Durable writes and barriers don't block.** On a flush-required device, a durable write's completion is handed back once a flush covering it succeeds. Flushes are shared with every other writer on the device. `barrier(&ticket, tag)` and `barrier_all(tag)` submit a barrier that completes the same way.
- **Belonging to one thread.** A submitter is not `Send`. On Linux's io_uring tier its ring belongs to its thread and is never touched by another.
- **Drop.** Dropping a submitter waits for everything in flight; nothing the device may still write is released early.
- **Buffers.** Buffers are shared with the blocking calls. The largest is `sub.max_buf()` (`StoreOptions::max_write`, 4 MiB by default).

---

## 14. Stores made before 0.5

From 0.5 store-io creates container format 2. A store made by 0.4 or earlier is format 1: it still opens read-only (`Store::open_readonly`, `store-io info`), and a writable open is refused with `Unsupported(FormatVersion)` before anything is written. Copy it into a new store:

```text
store-io copy data/orders data/orders-2
```

or from code:

```rust
use store_io::CopyOptions;

let report = store_io::copy_store("data/orders", "data/orders-2", CopyOptions::default())?;
println!("{} regions, {} bytes", report.regions, report.bytes);
```

- **The source is never written.** It is opened read-only; a writer cannot hold it meanwhile (`Locked`).
- **Everything comes across.** Every region keeps its name, kind, data size, cap, tag, generation, fill pattern and key; the slots keep their objects. Each region is laid out anew in one extent.
- **All or nothing.** The copy is built under a temporary name in the target directory (`store.sio.copying`, beside the copy's lock file), closed cleanly (a close that fails fails the copy), and renamed into place only when it is whole and durable: after a crash the target holds no store (copy again: the leftover is removed) or the whole copy.
- **The source stamp.** Beside the copy, before the rename, a copy writes `store.sio.source`: which store it was taken from and in what state, the copy as it was closed, and what it could not carry across ([FORMAT Part IV](FORMAT.md#part-iv-the-source-stamp-storesiosource)). It is what a swap of the copy into the source's place compares, so that the swap happens only if neither store has changed. It is not part of the store and no open reads it; it stays with its copy. A directory holding a stamp and no store (the copy moved away without it, or a swap not finished) refuses a copy or an import into it with `NotWritten(SwapPending)`: finish the swap, or remove `store.sio.source`.
- **Refused up front.** A source with unavailable regions or table entries that do not decode, or a stale or lost table page (all three unless `CopyOptions::accept_stale_pages`: section 15), a slot object too large for format 2 (format 1's slots hold 16 bytes more), or a target directory that already holds a store is refused before anything is created. A target device that needs larger blocks than the source's is refused (`NotWritten(Misaligned)`) before any data is copied.
- **Append positions** are not stored on disk in either format: after the copy, as after any open, position each append region with `resume_at` from your own records.
- **Trust.** The new store is created like any other: `CopyOptions::store` holds its options (`trust` among them; `store-io copy --override-refusal` for a device store-io refuses).

**Before you remove the old store.** Never remove a source because a copy or an import returned `AlreadyExists`. Any file named `store.sio` in the target gives that error: another store's, a broken one, or on Windows one still being deleted. (The docs of 0.5.0 to 0.6.7 said it means the copy is there. It does not.) What to do depends on what the copy returned:

| The copy or import returned | What to do |
|---|---|
| `Ok`, or nothing because the process died | Check the target as below, then remove the source. A target with no store in it (`NotFound`): run the copy again. |
| `DurabilityUnknown`, or may have | Keep the source, fix the device, and copy again into another, empty directory. The first target proves nothing, whatever it holds: after a failed flush a later one can succeed with nothing left to write (section 9). |
| `AlreadyExists` | Do not delete that file: it may be a store in use. Copy into another, empty directory. |
| Any other error | There is no copy. Keep the source. |

The check, with every writer of the source stopped until the source is gone: `store-io verify data/orders data/orders-2`, the same two paths in the same order as the copy, or from code:

```rust
use store_io::{CheckLimit, VerifyOptions};

let check = store_io::verify_copy("data/orders", "data/orders-2", VerifyOptions::default())?;
for problem in &check.problems {
    println!("not complete: {problem}");
}
// What the comparison cannot show, whatever its answer: decide on each one
// before going on.
let mut decided = true;
for limit in &check.limits {
    println!("not shown: {limit}");
    decided &= match limit {
        // Fine where the copy is to stay on this device anyway.
        CheckLimit::SharedBlocks => true,
        // An import, say: check what it may have left out.
        CheckLimit::NoStamp => false,
        // Look at it yourself: format 1, a copy somebody opened for
        // writing, and whatever a later release adds.
        _ => false,
    };
}
if check.is_complete() && decided {
    // Only here may data/orders be removed.
}
```

- **What it does.** Both stores are opened read-only and compared: every region's name, kind, generation, size, tag, cap, fill pattern and key, every byte of its data, a slot's object, and a shadow region's root, log position and pages, each page in use held to its checksum. If nothing differs, the copy's directory is synced, so that a power cut cannot take the copy's name back. No byte of either store changes, so the copy can still be swapped in afterwards (next).
- **What it holds.** No writer can open either store while it runs, and no other copy, import or swap can work in the copy's directory (`Locked`). The locks end with the call. The copy's directory must be writable: the lock file lies there.
- **What it costs.** Every data byte is read once from each store, in the background class: commits on the same devices go first. A shadow region that differs, or holds a damaged page, is then read again page by page, unpaced; the pages of its tree are read once more in any case.
- **An error is not an answer.** The check did not finish (a store in use, bytes a device cannot read). Keep the source. After `DurabilityUnknown` that copy is never proved: copy again into another directory. The same goes for a copy whose check was killed in its very last step: the next check says `Unproved`.
- **`store-io verify`** exits with 0 for a complete copy, 3 for one that is not (each reason on a line), and 1 if it could not finish. It lists the limits either way, **also with exit status 0**: read them before you remove anything, and never chain the removal to the command (`verify ... && rm`).

The problems, and what to do:

| `CopyProblem` | Meaning, and what to do |
|---|---|
| `Unproved` | The copy's call failed or was stopped after it put the copy in place, before its name was proved durable (or a check was, in its last step). A mark, `store.sio.unproved`, says so. Copy again into another, empty directory, whatever the copy holds. A power cut just after a good copy can bring the mark back, and another program holding the file open can keep it there: that copy is made again for nothing, and no bad one is ever taken for good. Only 0.8 and later leave the mark: a copy an older release made, whose call returned `DurabilityUnknown`, has none, and must be made again although the check may say yes. |
| `SameVolume` | Both stores have one volume id, which a copy or an import never has: one store reached by two paths (two mounts of one file system), which is no copy, or a plain copy of its file, which the check cannot tell from it. Make a copy with `copy_store`. |
| `Lossy` | The copy left something out when it was made (`accept_stale_pages`), by its stamp. Never remove the source on this check. |
| `NotWhole { why: NotClosed }` | The store was not closed cleanly, its process killed or the power cut: a slot's newer version whose header no longer reads then looks like a write the crash cut short, and is not reported until the store was opened for writing and closed. First, if its `report().metadata.damaged_slots` is not empty, compare its regions' names and sizes with your own records: a provision, growth or release may have been lost, and the next open for writing repairs a page listed as `InFlight` and reports it for the last time. Then open the store for writing, close it, and check again; the copy need not be made again. |
| `NotWhole { why: LostHeaderWrites }` | A header write cut short and never acknowledged, or a slot commit, recycle or growth that was lost, or an older version that was damaged, with nothing lost: check the regions in `report().metadata.lost_header_writes` against your own records. |
| `NotWhole`, any other reason | The store has damage its open reports ([section 15](#15-a-damaged-region-table-the-three-ways-out)). |
| `Shadow` | The shadow region differs there, or the page fails its checksum in either store: the source's own damage, copied, is told too. Read the page in the source: a source that cannot serve it has lost it already. |
| `Missing`, `Attributes`, `Bytes`, `Object` | The stores differ there. Right for an import whose append region was exported from its writer's handle, or after `resume_at`: it is restored without the bytes past its durable length, so compare its records up to that length. |

The limits. None is a difference between the stores; each is something nobody has shown:

| `CheckLimit` | What was not shown |
|---|---|
| `Format1` | The report of a format-1 store does not say when it serves an older copy of its table or of a region's header because the newer one is damaged (a slot's handle and the copy's report do: `may_be_older()`, `maybe_older`). The copy then holds the older version too, and the two compare the same. Check what matters in it against your own records. |
| `SharedBlocks`, `SharingUnknown` | The copy shares blocks with another file, or whether it does could not be read: both stores may have read the same blocks, and a device that loses them loses them for both. |
| `NoStamp`, `StampDamaged` | No source stamp that reads: an import, or a copy made before 0.6.3. What it left out is not known. |
| `OpenedSince` | The copy was opened for writing since it was made: somebody used it. Without a stamp, also a plain file copy of a store that was reopened after its creation. |
| `SourceUnproved` | The source carries the mark `store.sio.unproved`: it is itself a copy whose name was never proved, or the two were given the wrong way round. (With the copy's stamp there, the wrong way round is refused, `NotWritten(WrongWayRound)`.) |

**What a yes cannot tell.** That the source itself is right: the check finds what differs, and what each store reports as damaged. Both can hold the same older or wrong bytes, and compare the same, when:

- the device returned wrong bytes for an append or page region without an error: store-io keeps no checksum of them (yours may tell);
- the second version of a slot, of a region's header (its first recycle) or of a table page reads as zeros: it looks like one never written;
- the store crashed, a table write acknowledged before that was damaged, and an open for writing has repaired the page since.

Nor does it see where the copy lies or how it came there:

- a copy inside the source's directory (`data/orders/backup`) goes with it when that directory is removed;
- a copy moved or renamed by hand leaves its mark behind if only `store.sio` is moved, so do not move one before it is checked; and a directory renamed by hand is proved to hold the copy, not to keep its own name through a power cut.

So check your own records in the copy, and that every region you expect is there, before you remove the source. A yes covers the moment of the check: a writer let in after it can acknowledge writes the copy does not hold.

**Swapping the copy in.** To put the copy where the old store was, in one rename, run `store-io swap data/orders-2 data/orders` (or `store_io::swap_into("data/orders-2", "data/orders", SwapOptions::default().with_expect(report))`):

- **Cut short on Windows.** NTFS renames over a file in two steps, and a crash between them leaves no store in the old place and the copy, whole, still in its own. `open` and `create` there are refused with `NotWritten(SwapUnfinished)` instead of `NotFound` and a new, empty store. Run the swap again with the same copy: it finishes, also if you have written to that copy since. Until then the copy is the only store there is: do not remove it. If store-io 0.8 made a new, empty store there since, the swap still says `SwapUnfinished`: move that store's `store.sio` away, then run it again.
- **Only if nothing changed.** The swap compares both stores with the copy's stamp: if the old store was opened for writing since the copy (a writer may have acknowledged writes the copy does not hold), another file is under its name, or the copy itself was opened for writing, it is refused with `NotWritten(SourceChanged)` and nothing moves. Make sure first that the store in place is the one with your data, for the copy may be the only one that has it. Then remove the copy and its stamp (`store.sio` and `store.sio.source` in the copy's directory, and `store.sio.unproved` if it is there) and copy again. A source whose other volume slot is damaged is refused too, as the stamp cannot show a writer there ([FORMAT Part IV](FORMAT.md#part-iv-the-source-stamp-storesiosource)): open it for writing once, which heals the slot, then remove the copy and its stamp and copy again. The two directories must differ (`NotWritten(InvalidOptions)`).
- **Who holds what.** A writer of the old store, any handle of the copy, another swap into the old store's directory, or a copy into the copy's directory makes it `Locked`. Readers of the old store are left alone: they keep reading the old store until they close. A writer that tries to open the old path while the swap runs gets `Locked`; one that opened it just before the swap and took its lock after the swap returned ends up on the new store (its open checks the file it locked).
- **The new store is a different store.** It has the copy's volume id: receipts and tickets of the old store cover nothing in it.
- **Losses.** A copy that left anything out (`accept_stale_pages`) is swapped in only with `SwapOptions::accept_losses` (`--accept-losses`), else `NotWritten(LossyCopy)`; the counts come back in `SwapReport::losses`. Pass the copy's report as `SwapOptions::expect` where you have it: it holds the stamp of the copy it reports, so the report of any other copy, one of the same source too, is `SourceChanged`.
- **Crash-safe.** The source's directory is synced first, then the copy's, then the stamp removed. After a crash the old store or the new one is under the name; run the same swap again and it finishes (`SwapReport::resumed`) or, if the rename never happened, swaps. A swap that finished leaves no stamp, and run again is `NotWritten(NoStamp)`.
- **A drive that lost its backup.** A drive that reports that its power-loss backup has failed, and whose flushes may do nothing, is refused before anything moves, with the reason `BackupFailed`: copy the store to another drive instead. `SwapOptions::trust` allows the swap where you vouch for the drive, as for an open.
- **One file system.** Both directories must be on the same volume (`Unsupported(Platform)` otherwise, nothing moved). On Windows, a program that has the old store or the copy open without sharing deletes (some backup and scanning tools) stops the swap with `NotWritten(NameBusy)`, nothing moved: run it again (on a volume that is not local NTFS or ReFS it can be `DurabilityUnknown`: run it again too). A read-only old store stops it with `NotWritten(AccessDenied)` (Windows, a local NTFS or ReFS volume; nothing moved: allow the access, then run it again). The swap leaves a lock file, `store.sio.swap-lock`, in the old store's directory, created before any check (a refused swap leaves it too).

**Sharing blocks instead of writing them.** On a file system that can share blocks between files (XFS with reflink, btrfs), `CopyOptions::share` builds the same copy but lets each region's data share the source's blocks (a range clone) instead of writing it: fast, and almost no new space.

```rust
use store_io::{CopyOptions, ShareBlocks};

let opts = CopyOptions::default().with_share(ShareBlocks::Prefer);
let r = store_io::copy_store("data/orders", "data/orders-snap", opts)?;
println!("{} of {} bytes shared", r.shared_bytes, r.bytes);
```

- **When it shares.** Only from a format-2 source whose last close was clean, with nothing frozen, left out or uncertain, into a target on the same file system whose block the store's block is whole ones of. `ShareBlocks::Prefer` writes the copy as usual whenever any of that does not hold, also when the first clone is refused (the file system cannot share blocks, or cannot share them between these two files: a btrfs directory with copy-on-write turned off for one of them, say); `ShareBlocks::Require` refuses it (`NotWritten(NotReady)` for the source, `Unsupported(Clone)` for the file system). A region whose source data has holes (a store restored by a sparse-aware tool) is written either way, or refused with `Require`. Slots' objects and region headers are always written. The shared data is durable before each region's header, as written data is.
- **What it costs.** Both stores share blocks until either overwrites them, and an overwrite of a shared block allocates, so on XFS each store's next writable open finds the sharing and runs it at `FlushRequired` at most (section 8) until `Store::unshare` gives it blocks of its own (on btrfs every overwrite allocates anyway, so nothing more is reported). That is why the default is `ShareBlocks::Never`. A shared copy that fails leaves its temporary store, which shares the source's blocks too, until the next copy into the same directory removes it.
- **Not a backup of the media.** Both stores name the same blocks, and the source's data is never read, so a block the device can no longer read is not found by the copy (a written copy fails `Corruption(MediaError)` there) and is lost to both. Keep a written copy (`copy_store`, an export) where the copy must survive the source's device.
- **Windows and macOS** have no range clone in store-io yet: `Prefer` writes the copy, `Require` returns `Unsupported`.

---

## 15. A damaged region table: the three ways out

A format-2 store keeps its region table in pages, each written as two copies. When the newer copy of a page is damaged, store-io cannot tell whether that copy held a commit you were told was durable, so it never guesses:

- **The page is stale** (`report().metadata.stale_pages`): its regions are served from the older copy, **read-only**; a page with no readable copy at all is **lost** (`lost_pages`), its regions unknown.
- **Allocation is frozen** (`store.frozen()`): no provisioning, growth (within a region's capacity too), release or repair, while any page is stale or lost.
- **A region the open could not use** (a header that does not verify, an overlap, a name taken twice) is listed by `store.unavailable_regions()`, its space and name kept reserved.

The store still opens: everything else is readable, and most regions of confirmed pages stay writable (not one possibly superseded, one whose header carries a feature this version may not write, or one whose page may hold an accepted rollback while another page is stale or lost: those are read-only too). Nothing is repaired automatically. You choose:

**1. Release an unavailable region's entry: `release_unavailable(id)`.** Allocation must not be frozen. The entry's table page is rewritten without it; its space becomes free where no other region uses it, its name reusable. Its bytes are not touched. Refused for an entry another verdict of the open rests on (`NotWritten(Overlap)`, naming the region to repair first, or the one it may have superseded), and while its page cannot be rewritten (`NotWritten(Frozen)`: the page not confirmed, or holding an entry newer than the page's own last write). Order matters: repair the region the error names first.

```rust
for u in store.unavailable_regions() {
    println!("{u}"); // its name, id, kind and why; shadow regions too
    // Only one whose data you decided is gone. `NotWritten(Overlap)` names
    // the region to release before this one.
    if u.name == "scratch" {
        store.release_unavailable(u.id)?;
    }
}
```

**2. Accept a stale page as it is: `accept_page_rollback(&[page])`.** Its older copy becomes the page, written again over the damaged one and read back: whatever the page's newest commit did is given up (a region it created is gone, one it released is back). A page whose copies are both unreadable (lost) cannot be accepted, nor one holding an entry newer than the page's own last write (`NotWritten(Frozen)`: copy that store). The pages' regions become writable (not one possibly superseded, or with a header feature this version may not write), and allocation unfreezes, only once no page is stale or lost: until then a region of an accepted page may be one a given-up commit released, its space handed to a region of another stale page. Each accept is recorded (`store.repairs()`, for your own log).

```rust
let stale = store.report().metadata.stale_pages.clone();
store.accept_page_rollback(&stale)?;
// Unfrozen, unless a page is lost (then: copy the store).
assert_eq!(store.frozen(), !store.report().metadata.lost_pages.is_empty());
```

**3. Copy what can be copied: `copy_store` with `accept_stale_pages`.** For a store no repair can mend in place (a lost page, an entry no removal may lift), copy it into a new one (section 14), reading it as far as it can be read:

```text
store-io copy --accept-stale-pages data/orders data/orders-2
```

```rust
use store_io::CopyOptions;

let report = store_io::copy_store(
    "data/orders",
    "data/orders-2",
    CopyOptions::default().with_accept_stale_pages(true),
)?;
```

Every usable region is copied by its data size. A region of a stale page is copied **in full** (its whole capacity, and a growth its header lists when that overlaps nothing else and no page is lost), because its newest data may lie past what the older copy recorded. The report says what the copy cannot vouch for, and the tool prints it and exits with status 3:

- `verified_up_to`: each region copied in full, with the size its page recorded: only that much is known to be its data (unless it is also listed in `superseded`).
- `stale_pages`: each one's newest commit is given up in the copy too.
- `lost_pages`: their regions are unknown, none copied.
- `omitted`: the entries left out (the source's report says why).
- `maybe_older` (any copy): the slots whose object, and the logs and page regions whose generation, may be older than the last one, because the header's other copy in the source does not read (damage, or a write cut short that never returned). A slot is listed and never refused, because an ordinary crash in a commit that never returned leaves one looking the same; the copy's is written new and does not say so again. A log or a page region is refused, `NotWritten(MayBeOlder)`, unless you ask for it with `CopyOptions::accept_older` (`--accept-older`), and the copy's is then in doubt as the source's is. Settle it in the source first ([section 7](#7-recovery-read-only-open-scan-resume)).
- `superseded`: the regions that may hold another region's bytes. The source served them read-only; in the copy they are writable, so check them against your own records.

Which way: a damaged header with nothing stale is (1); a page torn by a crash, where you accept losing its last commit, is (2), then (1) for what it leaves unavailable; anything with a lost page, or that (1) and (2) refuse, is (3). Keep the old store until you have checked the result.

---

## 16. Pointing at durable bytes: dependent writes

A record that points at other bytes (an index entry naming a value, a commit record naming its pages) must never be durable before what it points at: after a crash it would name bytes that are not there. `append_after` and `write_after` take the receipts of what the write points at:

```rust
let (_at, value) = values.append_durable(b"the value")?; // a prefix receipt
let t = index.append_after(&[value], b"key -> value")?;
index.sync_through(&t)?;
```

A receipt exists only once its bytes are durable, so holding one is the guarantee. Two things are checked besides, before anything is reserved or written:

- **A receipt of an append region must be a prefix receipt** (`is_prefix()`): the kind `sync_through` and `append_durable` return. A receipt for one append's range (a `Submitter` barrier's) says nothing of the bytes before it: `NotWritten(NotPrefix)`.
- **Its region's generation must still be live.** A region recycled since is refused (`StaleGeneration`), one released `NotReady`. A receipt kept from an earlier open is refused until its region is resumed (`NotPositioned`), and once any open since resumed it with `resume_at` below the receipt's end (`StaleGeneration`: that open's appends overwrite from there). A slot's receipt is checked only for its slot being there.

Each dependency's region is held against recycle and release from when the write holds its lane until its space is reserved (a page write: until it is issued), never during the I/O. A recycle after that may still overwrite the bytes before the pointer lands: recycling data a durable pointer still names is your reclaim decision, as every reclaim is. Receipts are matched to the earlier opens of this process: if the store was opened in between by something this process did not see (another process), or one of its closes was not clean, every receipt of an append region from before that open is refused (`StaleGeneration`), since that open may have appended over it. A container copied by another tool has the same volume id; a receipt of the original is, to the copy, another store's. A receipt of another store is checked only for being a prefix where it must be. A `Submitter` has the same calls, refusing with the buffer: `append_after(&region, &deps, buf, mode, tag)` and `write_after(&region, &deps, pos, buf, mode, tag)`.

---

## 17. Durable together across devices: StoreSet

A commit spread over several devices (data on one, its index on another, a log on a third) needs every part durable before it acknowledges, and each device flushed once, not one after the other. A `StoreSet` holds one store per device and makes tickets of any of them durable in one call:

```rust
let set = StoreSet::new([data_store.clone(), index_store.clone()])?;
let t1 = data.append(value)?;
let t2 = index.append(entry)?;
let receipts = set.barrier(&[&t1, &t2])?; // one flush per store, in parallel
```

Each store is flushed at most once per call; the calling thread flushes one store itself and hands the others to their stores' flush threads, so the call takes about as long as the slowest device's flush. Stores on one device are flushed separately too, but their flushes meet in that device: on the dev box's NVMe drive two of them took as long as one after the other. A power-safe store is not flushed unless a region of it forces data sync. A store's failure is its own: its flush failing poisons that store only, and `barrier_each` returns one result per ticket for a caller deciding a quorum; `barrier` returns the first failing ticket's error after flushing every store. A store whose flush hangs is released by its poison (`Store::poison`, from your watchdog), except the one the calling thread flushes itself: a flush system call cannot be interrupted. Concurrent calls on one set wait only on the stores' own flushes, which they share; each has its own answers.

Dependent writes across devices go through the set, so a dependency on any of its stores is checked (prefix, live generation) and held as one of the region's own store's would be:

```rust
let (_at, value) = values.append_durable(b"the value")?;   // store A
let t = set.append_after(&index, &[value], b"key -> value")?; // index on store B
```

**Copies on several devices.** `ditto` appends the same bytes to a region on each of several stores, refused before any write unless every pair of them is on devices known to be distinct, read afresh at each call; the copies are written one after another and made durable together by `barrier`, and which copies a commit needs (a quorum) is yours to decide:

```rust
let copies = set.ditto(&[&log_a, &log_b], record)?;      // one result per copy
let written: Vec<&WriteTicket> = copies.iter().filter_map(|c| c.as_ref().ok()).collect();
let receipts = set.barrier_each(&written)?;
```

Reading each device's identity is on a ditto's path: about 0.2 ms per store on Windows (a few storage queries) and 0.3 ms on Linux (a walk of sysfs), measured in D-145, about what an append costs; beside a flush it is small, and the barrier after a ditto flushes the stores in parallel.

`distinct(i, j)` tells whether two stores share no physical device, read afresh at each call (a volume moved online changes it); it is `Some(false)` whenever either device's identity is incomplete, as it is on most virtual and cloud disks. Like `sync_through`, a ticket behind the calling thread's own unreaped `Submitter` appends waits for completions only that thread can reap.

---

## 18. Shadow paging: transactions on pages

A page region is overwritten in place: a write torn by a power cut leaves a page half old, half new, and keeping several pages consistent is yours to arrange. A **shadow region** does that for you. Its logical pages change only through transactions, and a commit never overwrites a page any durable version reaches: it writes the new pages and the tree pages above them to free physical pages, flushes them, then writes a new root to the header slot not holding the root in use. A crash leaves the old version or the new one, whole. Use one for a B-tree, an index or any structure whose pages must change together; keep append regions for logs.

```rust
let region = store.provision_shadow_region("index", 10_000)?; // 10,000 pages of the block size

let mut t = region.begin()?;
t.write(7, &page_a)?;                 // one whole page each
t.write(8, &page_b)?;
let done = t.commit_at(b"my root", log_pos)?; // durable when it returns
assert_eq!(region.version(), done.version);

let snap = region.snapshot()?;        // one version, held for reading
let mut buf = vec![0u8; region.page_size()];
snap.read(7, &mut buf)?;              // a page never written reads as zeros
```

**What it costs.** Provisioning writes the whole extent once (the store's fill pattern), as every region does. The extent holds `N` physical pages: the logical pages, the tree's map and directory pages, and a reserve of spare pages for the pages a commit writes while the previous version still holds the old ones. The default reserve is twice the logical pages, so `N` is about three times them and any one commit may rewrite every page. A smaller reserve (`ShadowOptions::with_reserve`) saves space and limits how much one commit, or the commits a live snapshot holds back, can change; the format's least always leaves room for a one-page commit. A page is one device write: `page_size` goes from the block size up to the store's `max_io`.

**Transactions.** `begin` starts one on the version in use; one is open on a region at a time. `write` takes one whole page and reserves the room its commit needs, so a commit never runs out of space: when the region has too few free pages, `write` returns `NotWritten(RegionFull)` with nothing taken, and the transaction stays usable (commit what it holds, or let old snapshots go and write again). `read` on the transaction sees its own writes. Dropping it uncommitted gives its pages back. `commit_at` stores your root bytes (the root of your own structure: up to the block size less the slot header and the directory entries, about 3.8 KiB with 4 KiB blocks) and a log position with the version; `commit` stores no position.

**Snapshots.** A snapshot holds one version: its pages are not reused until it drops, so a reader sees the same bytes however many commits follow. A long-lived snapshot holds back the pages later commits replaced, and with them free space (`oldest_snapshot` tells which version is oldest). Every read checks the CRC of each tree page and of the data page against what its parent holds: a failure is `Corruption`, never wrong bytes.

**After a crash: rollbacks.** Opening a store judges both header slots of each shadow region. Usually the newer one is whole and is used, with nothing to report. When the newer slot is damaged (torn by a crash, or decayed since), the older version is served and the open reports a **rollback** in its `MetadataReport::shadow_rollbacks` and in `region.rollback()`: the version served, what was lost (`Lost { version }`, `PossiblyLost { version }` or `NoneLost`) and the likely cause (`UncleanStop`: a commit torn in flight, most likely never acknowledged; `Decayed`: treat the lost commit as acknowledged). While a rollback is reported the region refuses commits, so nothing is built on top of it by accident. What to do:

1. Read the served version as usual. The rollback carries no log position: take a snapshot of the served version, and its `log_position()` is where that commit stood in your log.
2. Replay your log from that position: whatever the lost commit held is in the log after it. For this to work, **keep your log back to the log position of the commit before the last one**: `version()` is normally the last commit, and a rollback serves the older root (after an accept both slots hold the same root, so the last position is enough until the next commit).
3. `region.accept_rollback()` gives the loss up and returns the new version (stamped above every number the lost commit may have held, so no version number names two states). Commits are allowed again; commit what you replayed.

`accept_rollback` reads and judges the region again first, and refuses with `SourceChanged` if the region no longer judges as reported (reopen to see why). A store opened read-only reports rollbacks and serves reads, and accepts nothing.

**Memory.** An open region keeps a bitmap of free physical pages (`N / 8` bytes, about `3 * pages / 8` with the default reserve), 4 bytes for each page waiting for reuse, and a cache of up to 64 tree pages or 4 MiB, whichever is smaller. Opening walks both versions' trees and needs two more bitmaps for the walk, dropped when it ends; an allocation that fails fails the open (`PoolExhausted`) rather than guessing. A region of a million pages opens in about a quarter of a second on the dev box.

**Damage.** A shadow region whose header slots cannot be judged (both unreadable, a fork, a header that belongs elsewhere) is listed by `store.unavailable_regions()` (kind `Shadow`) with its reason; its name stays reserved, a lookup returns `Corruption` naming it, and `release_unavailable(id)` releases its entry. A region either of whose header slots shows a `ro_compat_flags` bit this version does not know is read-only: open it with the release that wrote it.

**Copies and limits.** `copy_store` copies shadow regions from their version in use, checking the copied tree before the target region exists; the copy reports no rollback, and its header slots are fresh: what this release reads is carried, a header feature it does not know is not, and the copy is writable. A region with a rollback reported is refused, with or without `accept_stale_pages`: accept it first, then copy. A copy never shares a shadow region's blocks (refused before anything is created with `ShareBlocks::Require`, written by bytes otherwise). Export never carries a shadow region: `export` refuses a store holding one, and `export_with` a selection naming one; a selection without one exports as usual.

---

## 19. Background work: pacing, read streams, export and import

**Pacing.** Scans, read streams, exports, imports, copies, unshares and `Submitter`s configured as background (`SubmitterConfig::class`) are background work (I/O class `Background`). It goes out in pieces of `background_io` (256 KiB by default; a copy's fill, an unshare, and on NTFS and ReFS an export's writes to files take up to 1 MiB while nothing commits), and while any store on the same device has committed within `commit_quiet` (5 s by default) each background call keeps one piece in flight; otherwise up to `background_unpaced` (16). So commits meet little background I/O at the device, and background work runs at full depth when nothing commits. CI gates a commit's p99 with one background writer at no more than 2x idle (G19). Pacing never changes what is written or when it is durable.

A layer that commits rarely but needs each commit fast can keep the device paced while its transactions are open:

```rust
let hold = store.commit_hold(); // background work on this device stays paced
// ... transactions ...
drop(hold);                     // idle: background work may run at full depth
println!("{:?}", store.qos());  // pacing now: active, budget, pieces in flight
```

`background_pacing: false` turns pacing off (for measurements); `background_autotune` lets the budget rise while commits stay within 1.25x of the paced latency (opt in: commits may then run at up to 1.4x it). A read its caller waits on can opt out of pacing with the `Read` class (`ScanOptions::with_class`, `StreamOptions::with_class`); it then competes with commits unpaced.

**Read streams.** `read_stream` returns a region's bytes in order as owned chunks, with several reads in flight, for a shipment or a checksum that processes bytes as they arrive:

```rust
let pages = store.page_region("pages")?;
for chunk in pages.read_stream(0..pages.size())? {
    let chunk = chunk?;                 // a range the device cannot read is one error item
    ship(chunk.offset(), chunk.bytes()); // the chunk owns its buffer; drop it when done
}
```

An append region streams its durable prefix, and only once positioned (on the writer's handle, or after `resume_at`): to replay a log after a reopen, `scan` it ([section 7](#7-recovery-read-only-open-scan-resume)).

A chunk may be held while the next one is read, up to the stream's `lend` (`StreamOptions::with_lend`); asking for one more while all are held returns `NotWritten(TooManyInFlight)` and the stream goes on once one is dropped. `store.prefetch(&ranges, opts)` reads several regions' ranges (each made by `stream_range`) as one stream. A page region's stream is no snapshot: a write made meanwhile may show in it.

**Export and import.** `Store::export` pushes a store, region by region with its attributes, to a sink, for backup, restore or shipping a replica. Two sinks come with store-io: `file_sink` writes a directory (one file per region and a `regions.info` record with a CRC-32C of every 1 MiB span), and `store_sink` builds a new store directly. `import` reads an export back (from a `file_source`, or your own `ImportSource`) into a new store:

```rust
let store = store_io::Store::open("data/orders")?;
let mut sink = store_io::file_sink("backup/orders", store_io::FileSinkOptions::default())?;
let report = store.export(&mut sink).map_err(|e| e.error)?;
assert!(report.complete); // the directory is a backup only once this is true

let mut source = store_io::file_source("backup/orders", Default::default())?;
store_io::import(&mut source, "restored/orders", store_io::ImportOptions::default())
    .map_err(|e| e.error)?; // renamed into place only when whole and durable
```

- **A backup is all or nothing.** A `file_sink` directory without a whole `regions.info` is never taken for an export, and an import or a `store_sink` renames its store into place only when it is whole and durable: after a crash the target holds nothing or the whole store.
- **Nothing is hidden.** A media error fails the export at once. A damaged table can be exported as far as it can be (`ExportOptions::accept_stale_pages`, from a read-only open); what was left out travels in the header's `VolumeFacts`.
- **What a reopened store exports.** A positioned append region exports its durable prefix; after a reopen (before `resume_at`) its whole data area. A page region exports its pages as read, so on a writable store bytes not yet durable, or written while the export runs, can be in it: export from a read-only open for a copy of durable bytes only. The imported append region's `durable_len` is where to `resume_at`.
- **Your own framing.** An `ExportSink` of your own sees the header, each region's info and its chunks in order; `ExportHeader::to_bytes` and `RegionInfo::to_bytes` give the records to frame them with, and an `ImportSource` of your own feeds them back (store each record's length with it: a later version's may be longer). Everything an import is given is checked as untrusted.

Shadow regions are not exported: `export` refuses a store holding one, and `export_with` exports a selection without them; `copy_store` copies them.

---

<div align="center"><sub>Apache-2.0 OR MIT &middot; &copy; 2026 James Gober</sub></div>
