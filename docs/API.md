# store-io &mdash; API Reference

> Every public item of the `store-io` crate, grouped by what it is for. The [guide](./GUIDE.md) shows how they fit together; [docs.rs](https://docs.rs/store-io) has the full rustdoc, which this file mirrors.

**Status: 0.x.** `0.x` releases make no compatibility promise; the SemVer promise starts at `1.0`.

---

## Contents

1. [Opening stores](#1-opening-stores)
2. [Append regions](#2-append-regions)
3. [Page regions](#3-page-regions)
4. [Batches](#4-batches)
5. [Slots](#5-slots)
6. [Directories](#6-directories)
7. [Positions, tickets and receipts](#7-positions-tickets-and-receipts)
8. [Scans](#8-scans)
9. [Space](#9-space)
10. [Device evidence and trust](#10-device-evidence-and-trust)
11. [Errors](#11-errors)
12. [The engine and platforms](#12-the-engine-and-platforms)
13. [The `store-io` tool](#13-the-store-io-tool)
14. [Stores on several devices](#14-stores-on-several-devices)
15. [Shadow regions](#15-shadow-regions)

Every call blocks until its I/O is done. Handles (`Store`, regions, slots) are cheap to clone and safe to share between threads.

---

## 1. Opening stores

### `Store`

| Item | Description |
|---|---|
| `Store::create(path, StoreOptions) -> Result<Store>` | Creates a store in `path` (a directory of its own; created if needed). Probes the device and refuses unsafe or unverified devices unless the options' `trust` says otherwise. |
| `Store::open(path) -> Result<Store>` | Opens an existing store for writing with default options. Takes the ownership lock, flushes whatever a dead owner left in the device cache, and verifies every region against its header. A store of container format 1 (made before 0.5) is refused (`Unsupported(FormatVersion)`) before anything is written: open it read-only, or copy it to format 2 with `copy_store`. |
| `Store::open_with(path, StoreOptions) -> Result<Store>` | As `open`, with explicit options. |
| `Store::open_readonly(path) -> Result<Store>` | Opens for reading and recovery with one handle that has no write rights, so it works on a read-only mount or a write-protected copy; nothing on disk changes. Takes the shared form of the ownership lock: other readers may open the store at the same time, and no writer runs meanwhile. |
| `Store::create_with_host(path, StoreOptions, HostOptions)`, `open_with_host(path, StoreOptions, HostOptions)`, `open_readonly_with_host(path, StoreOptions, HostOptions)` | As `create`, `open_with` and `open_readonly_with`, placed and registered as the `HostOptions` ask ([below](#hostoptions)). Placement never fails the call; what it came to is in `report().numa`. |
| `store.append_region(name)` / `page_region(name)` / `slot(name)` | Looks up an existing region or slot. Never creates one. A name the region table holds but open could not use returns `Corruption` naming the region (`Truncated`, `HeaderCrc` or `Metadata`), never `NotFound`. |
| `store.unavailable_regions() -> Vec<UnavailableRegion>` | Regions the region table names that open could not use, each with its name, id, kind and reason (`Unavailable`): the container is too short, neither header copy is valid, the header holds impossible values, belongs to another region, or says released. Empty for a healthy store. Their names stay reserved. Live: a repair removes its entry. |
| `store.frozen() -> bool` | Allocation frozen: a table page is stale or lost (format 2). No provisioning, growth beyond capacity, release or repair until no page is (`accept_page_rollback`), or copy the store (`copy_store` with `accept_stale_pages`). |
| `store.repair_unavailable(id) -> Result<()>` | Releases an unavailable region's table entry (format 2, not frozen; an entry of an unknown kind too, by id). Its page is rewritten without it; its space becomes free where no other region uses it, its name reusable; its bytes are not touched. `NotWritten(Overlap)` (naming the region) for an entry another verdict of the open rests on; `NotWritten(Frozen)` while its page cannot be rewritten (not confirmed, or holding an entry newer than its own last write). See [GUIDE §15](GUIDE.md#15-a-damaged-region-table-the-three-ways-out). |
| `store.accept_page_rollback(pages) -> Result<()>` | Accepts stale table pages as their older copies (format 2): each rewritten over its damaged copy and read back, its newest commit given up. Every page is checked first (a lost page: `NotWritten(NotReady)`; a page holding an entry newer than its last write: `NotWritten(Frozen)`). Regions become writable (not a possibly superseded one, or one with a header feature this version may not write) and allocation unfreezes once no page is stale or lost. A failure after the rewrite poisons the store (the next open decides the page). |
| `store.repairs() -> Vec<Repair>` | What this handle's repairs and accepts did (`EntryReleased`, `InvalidEntryReleased`, `PageAccepted`, and for shadow regions `ShadowEntryReleased` and `ShadowRollbackAccepted`), for your own log; store-io prints nothing. `store.report()` stays what the open found. |
| `store.provision_append_region(name, bytes)` | Creates an append region with at least `bytes` of data area, writing and verifying every block first. |
| `store.provision_page_region(name, bytes)` | Creates a page region likewise. |
| `store.provision_slot(name)` | Creates a small-object slot. |
| `store.regions() -> Vec<(String, RegionKind)>` | Names and kinds of the ready regions (shadow regions are listed by `shadow_regions`, [section 15](#15-shadow-regions)). |
| `store.report() -> &StoreReport` | The evidence, class decision, block size, table capacity, volume id, owner generation, unavailable regions and `unavailable_shadow`; for format 2, `metadata` (`MetadataReport`): clean close, stale and lost pages, the volume record stale, the heal, the freeze, why read-only, retried reads, `shadow_rollbacks` (every shadow rollback the open reported, [section 15](#15-shadow-regions)), and `damaged_slots`, every candidate and damaged slot of the volume record and the pages (`DamagedSlot`: the pair, slot A or B, and `SlotDamage::Older`, `InFlight` or `Damage`). `Display` prints a readable report. |
| `store.space() -> SpaceReport` | See [Space](#9-space). |
| `store.reserve(bytes, tag)`, `set_cap(tag, cap)`, `extent_of(bytes)` | See [Space](#9-space). |
| `store.observe() -> Snapshot` | Event counters (writes, bytes, reads, barriers, flushes, split writes, refused writes, media errors, dependency receipts of dependent writes) and sampled latency histograms per stage (write, read, barrier, flush, slot commit, provisioning). Writes, reads and barriers are the data path (metadata writes are not counted); media errors are counted once per unreadable range reported. Recorded only with the `observe` feature, which is off by default and costs nothing when off; on, 18.5 ns per durable write on one thread and about 20.7 ns with every core busy [measured, harness `observe-cost`]. All zeros without it. The types are in `store_io::observe`. |
| `store.oldest_outstanding() -> Option<Outstanding>` | The oldest operation still in flight on the store's queues: its age and whether it is a device flush. For a watchdog the caller owns (store-io keeps no timer): poll it, and call `store.poison()` when the age passes your deadline. The age counts from the first call that saw the operation, and restarts when a queue's oldest operation completes, so it is a lower bound within one poll interval, and a long but progressing job (a large provisioning) never looks hung. Covered: the store's shared queues, its parallel queues and its flush lane, and the one-piece writes and barrier flushes an inline platform (Linux, macOS) makes without a queue, each under a busy mark of its own (D-184). Not covered: whole-file flushes during provisioning, directory syncs, and `Directory`. The I/O path pays a busy mark per queue, on a cache line of its own (about 1-2 ns per operation and one plain store per completion; a write or flush made without a queue, one compare-and-swap and one release store, the write's buffer included when it fits its slot's); the call reads a coarse clock once. |
| `store.submit_pool_threads() -> Option<usize>` | Worker threads in the submit pool that runs this store's multi-write page batches and large reads concurrently (Linux synchronous tier), once this store's first such call has started its parallel queues; `None` before that, if they could not be started, and on backends that need no pool. |
| `store.poisoned() -> Option<FirstCause>` | The failure that poisoned the store, if any: every later write and barrier fails with `Poisoned`. A cheap check for a health probe. |
| `store.domain_stats() -> DomainStats` | Flushes issued, barriers that joined another's flush, barriers that led one, and receipts returned without a barrier because the target was already durable (`already_durable`). |
| `store.poison()` | Poisons the device's barrier domain on purpose: every later write and barrier fails. |
| `store.volume() -> VolumeId` | The store's identity. |

Names are 1 to 24 bytes with no NUL. `Store` derefs to `engine::Store<NativePlatform>`, so everything there is available.

### `StoreOptions`

| Field | Default | Meaning |
|---|---|---|
| `trust: Trust` | none | Certificate, attestation and override inputs to the class decision. |
| `block_size: Option<u32>` | device's | Minimum block size; the device may require more. |
| `log2_table_slot: u8` | 14 | Region-table slot size as a power of two (a 16 KiB table page holds 169 regions; the table holds 65,536 by default). |
| `max_io: usize` | 1 MiB | Largest single I/O of the blocking calls, and the batch buffer size. |
| `max_write: usize` | 4 MiB | Largest single submitter operation: one buffer, one OS write or read (rounded up to a power of two, at most 1 GiB). |
| `large_buffers: u32` | 8 | Pool buffers of `max_write` bytes (0: the submitter's largest operation is `max_io`; at most 16,777,215). |
| `buffers_per_class: u32` | 64 | Pooled buffers per size class (at most 16,777,215). |
| `queues: usize` | CPU count (0) | I/O queues shared by blocking calls. |
| `queue_depth: u32` | 64 | Operations in flight per queue. |
| `t3_pool_threads: u32` | CPU count, at most 32 (0) | Worker threads of the submit pool that runs a page batch's writes and a large read's pieces concurrently on the Linux synchronous tier. Shared by every store on one platform and sized by the first of them that uses it, at most 256; each store opened through the simple API has a platform, and so a pool, of its own. At 0, an export's reads and the writes of a `FileSink` or `StoreSink` on a RAM-backed device run on one pool for the whole process, one worker per CPU, so a source and its sink share it (D-195). Other backends ignore it. |
| `append_window: u64` | 16 MiB | Bytes an append may start ahead of the oldest incomplete one on its region (in blocks, rounded down to a power of two, or the region rounded up when it is smaller; 2 to 2^20 of them; 8 bytes of memory per block per append region). |
| `keyed_fill: bool` | `false` | Fill new regions with a keyed incompressible pattern instead of zeros. |
| `register_file: bool` | `true` | Linux io_uring: register a read-only twin of the container with each `Submitter`'s ring as a direct descriptor, used by reads (D-078, D-107). Best effort; what registered is in `Store::io_path()`. Buffers are never registered (D-107). |
| `linux_tier: LinuxTier` | `Auto` | Linux only. `Auto`: io_uring where the kernel accepts store-io's rings, else the synchronous tier. `Uring`: io_uring or the store is not created. `Sync`: one blocking system call per operation. The choice and its reason are `StoreReport::io` ([PLATFORMS](PLATFORMS.md#the-io-queue)). |

### `HostOptions`

NUMA placement (PLANNING R5.11) and a memory registrar (R5.12), beside `StoreOptions` (a separate type in 0.6.x: `StoreOptions` gains no fields until 0.7, when these join it). `#[non_exhaustive]`; built from `HostOptions::default()` (nothing placed, no registrar).

| Item | Description |
|---|---|
| `.numa(NumaPolicy)` | `NumaPolicy::Off` (default): nothing placed. `NumaPolicy::DeviceNode`: the store's pool on the NUMA node the device reports (`DeviceFacts::numa_node`), placed before anything touches it (Linux `mbind` with `MPOL_PREFERRED`: the node first, another only when it has no free page; Windows `VirtualAllocExNuma`), and the flush thread restricted to that node's CPUs (Linux `sched_setaffinity`; Windows the node's primary processor group). macOS places nothing (`Unsupported`). `#[non_exhaustive]`. |
| `.registrar(Arc<dyn Registrar>)` | Told of every arena the store maps (its pool, the short-lived pool an open reads the metadata with, its direct-write slots): `register(base, len)` once each, after the arena is mapped, placed and protected and before any buffer is used; `unregister(base, len)`, with the same range, before it is unmapped: when the last reference goes (the store's last handle and every buffer taken from it, so possibly on your own thread after the store closed; the metadata pool before `open` returns) and on every failure path of `create` and `open`. Both methods do nothing by default, cannot fail, and must not panic or call back into the store: a panic in `unregister` leaks the mapping (and aborts if the thread is already unwinding). Nothing for persistent memory. |
| `StoreReport::numa: NumaReport` | `policy`, `node` (the probe's), `arena` and `flush_thread()`, each a `NodePlacement`: `NotAsked`, `NoNode` (the device reports none), `NoThread` (read-only, a device that needs no flush, or no thread could start), `Unsupported`, `Placed { node }`, `Failed { node, code }` (the system refused; the store runs as without). A store asked to place starts its flush thread at create or open, so `flush_thread()` is decided before the call returns. Printed by the report's `Display` when asked. All `#[non_exhaustive]`. |
| `Registrar` | `store_io::Registrar` (from `store-io-buf`): `Send + Sync`, `register` and `unregister`, no-op defaults. |

On one node placement is a no-op: node 0 is placed, or reported `Unsupported`.

---

## 2. Append regions

`AppendRegion`: store-io picks each append's position; a written block is never written again.

| Item | Description |
|---|---|
| `append(&[u8]) -> Result<WriteTicket>` | Appends at least one byte, starting on a block boundary, zero-padded to the next. Returns once the write has completed; not yet durable. Any size: large data is written in pieces kept in flight together. |
| `sync_through(&WriteTicket) -> Result<DurableReceipt>` | Makes everything appended up to and including the ticket durable. |
| `append_durable(&[u8]) -> Result<(RegionPos, DurableReceipt)>` | `append` then `sync_through`. |
| `append_after(&[DurableReceipt], &[u8]) -> Result<WriteTicket>` | `append` for a record that points at durable bytes, given their receipts; see [GUIDE section 16](GUIDE.md#16-pointing-at-durable-bytes-dependent-writes). Refused before anything is reserved: `NotPrefix` (a receipt of an append region that is not a prefix receipt), `StaleGeneration` (its region recycled since, or an earlier open's receipt once an open since resumed its region below the receipt's end), `NotReady` (released), `NotPositioned` (an earlier open's receipt, its region not yet resumed). |
| `batch() -> AppendBatch` | A batch of appends; see [Batches](#4-batches). |
| `combining() -> Result<CombiningRegion>` | Claims the region for write combining; see [`CombiningRegion`](#combiningregion). On a region already claimed, another handle to the same tail. Refused `TooManyInFlight` while appends are in flight, or while a `recycle` or `release` it raced is under way (retry once they drain or it ends), `NotPositioned` before `resume_at` after a reopen. |
| `read(offset, &mut [u8]) -> Result<usize>` | Reads raw bytes at a block-aligned offset (any length). Copies from store-io's own aligned buffers (direct I/O needs aligned memory, and a read whose wait fails stays in flight, so it never targets your memory); `scan` lends those buffers, and a `Submitter`'s `read_append` reads into one you take with `take_buf`: no copy. |
| `scan(from, visit) -> Result<ScanSummary>` | Reads the region in order; see [Scans](#8-scans). |
| `scan_with(from, ScanOptions, visit) -> Result<ScanSummary>` | As `scan`, of the options' class: `Background` (the default) or `Read`; see [Scans](#8-scans). |
| `resume_at(offset) -> Result<u64>` | After a reopen, positions the next append at `offset` rounded up to a block. Appends are refused (`NotPositioned`) until called. Never moves backwards. Refused on a read-only store (`NotWritten(ReadOnly)`), which flushes nothing at open, and while the region is claimed for combining (`InvalidOptions`). |
| `recycle() -> Result<AppendRegion>` | Starts the next generation with its append position at 0; returns its handle. |
| `release(self) -> Result<()>` | Gives the region's space back. |
| `generation() -> Generation` | The generation this handle writes. |
| `tail()`, `durable_through()`, `len()`, `is_empty()`, `block_size()` | Next append position, contiguous durable prefix, data-area size, block size. |
| `set_force_data_sync(bool)`, `force_data_sync()` | Every barrier on the region issues a data sync, even on a power-safe store (also on page regions and slots). Runtime only: set it again after each open. |

---

## 3. Page regions

`PageRegion`: blocks you address yourself, overwritten in place.

| Item | Description |
|---|---|
| `pos(offset) -> Result<RegionPos>` | A checked position: block-aligned and inside the region. |
| `write(RegionPos, &[u8]) -> Result<WriteTicket>` | Writes whole blocks (any number). |
| `sync_through(&WriteTicket) -> Result<DurableReceipt>` | Makes the ticket's write durable, with every other write to the store that completed before the call. |
| `write_durable(RegionPos, &[u8]) -> Result<DurableReceipt>` | `write` then `sync_through`. |
| `write_after(&[DurableReceipt], RegionPos, &[u8]) -> Result<WriteTicket>` | `write` for pages that point at durable bytes; checked as `append_after`. |
| `batch() -> PageBatch` | A batch of page writes. |
| `read(RegionPos, &mut [u8]) -> Result<usize>` | Reads any length at a position. Copies, as an append region's `read` does; `scan` and a `Submitter`'s `read_page` do not. |
| `scan`, `scan_with`, `recycle`, `release`, `generation`, `block_size`, `len`, `is_empty` | As for append regions. |

---

## 4. Batches

### `AppendBatch`

Records packed back to back in the device's own buffers; one reservation, the fewest writes, one barrier.

| Item | Description |
|---|---|
| `append(&[u8]) -> Result<u64>` | Adds a record (copied once); returns its offset within the batch. |
| `append_with(len, impl FnOnce(&mut [u8])) -> Result<u64>` | Adds a record encoded in place in a zeroed slice, with no copy. At most `max_in_place()` bytes. |
| `commit() -> Result<(RegionPos, DurableReceipt)>` | Writes the batch and makes it durable. A record's region offset is the returned position's offset plus its batch offset. |
| `write() -> Result<(RegionPos, WriteTicket)>` | Writes without the barrier. |
| `len()`, `is_empty()`, `bytes()`, `clear()`, `max_in_place()` | Records and bytes staged; drop them; the in-place limit. |

A batch holds at most what the buffer pool can lend (`buffers_per_class × max_io`); an append beyond that fails with `PoolExhausted` and leaves the batch unchanged.

### `CombiningRegion`

An append region claimed by `AppendRegion::combining()`: small records from any number of callers copied back to back into one tail in memory (one pooled buffer of `max_io` bytes) and written together, as one append of whole blocks, when the next record does not fit, at `flush_through` or `sync_through`, and when the last handle drops. After each tail write the next record starts at the next block boundary, the last block zero-padded. A thousand 64-byte records and one `sync_through` are one 64 KiB write and one flush.

| Item | Description |
|---|---|
| `append(&[u8]) -> Result<Packed>` | Copies a record of 1 to `max_record()` bytes into the tail; returns where it lies. Refused before anything changes: `Empty`, `TooLarge`, `RegionFull` (the record would end past the region's data size). `PoolExhausted` if the tail needs a buffer and none is free. |
| `flush_through(&Packed) -> Result<WriteTicket>` | Writes the record's tail if it is not written yet, checks that every append up to it has completed (`Poisoned` if a tail before it failed to write), and returns a ticket for the blocks holding it (every caller gets its own, whoever wrote the tail): usable with `AppendRegion::sync_through` and any barrier that takes tickets. |
| `sync_through(&Packed) -> Result<DurableReceipt>` | `flush_through`, then the region's barrier. |
| `read(offset, &mut [u8]) -> Result<usize>` | As `AppendRegion::read`; bytes still in the tail are served from it (`AppendRegion::read` and `scan` read the device only, so they do not see them). |
| `max_record()`, `region()`, `clone()` | The largest record; the region; another handle to the same tail. |

`Packed`: `offset()`, `end()` (region offsets of the record, not block aligned) and `generation()`; checked like a ticket (`ForeignPosition`, `StaleGeneration`).

While any handle lives, the region refuses every other way to move its tail: `append`, `append_after`, batches, `Submitter` appends, `resume_at`, `recycle` and `release` are `NotWritten(InvalidOptions)`, refused before the region's gate closes, so nothing else on the region sees them. (A `recycle` or `release` racing the first `combining()` call may close the gate for a moment before it sees the claim and reopens it: other calls on the region in that moment are refused `StaleGeneration` or `NotReady` as if it were gone, except the combining handle's own, which wait it out.) A handle holds no gate pass between calls; the last one gives the tail's buffer back to the pool. The last drop writes the tail and may block; if that write fails the store is poisoned (the announced records must not be overwritten), so call `flush_through` or `sync_through` on the last record first to see the error. A record not yet written is lost on a process crash as well as a power loss. A record format read back with `scan` must tolerate zeros at the end of a group (see [GUIDE section 4](GUIDE.md#4-durable-now-or-batched)).

### `PageBatch`

| Item | Description |
|---|---|
| `write(RegionPos, &[u8]) -> Result<()>` | Adds a write of whole blocks (checked now, copied once). |
| `write_with(RegionPos, len, impl FnOnce(&mut [u8])) -> Result<()>` | Adds a write encoded in place. |
| `commit() -> Result<DurableReceipt>` | Refuses overlapping writes (`NotWritten(Overlap)`) before any I/O, then submits every write together and issues one barrier. |
| `len()`, `is_empty()`, `clear()` | Writes staged; drop them. |

---

## 5. Slots

`Slot`: a small object that reads back as exactly the old or exactly the new version after any crash.

| Item | Description |
|---|---|
| `commit(&[u8]) -> Result<DurableReceipt>` | Commits a new version: one block write, one barrier. |
| `read() -> Option<Vec<u8>>` | The current version, or `None` if never committed. |
| `capacity() -> usize` | The largest payload: the block size less 192 bytes of headers (3,904 bytes at 4 KiB; a format-1 slot, less 176). |

---

## 6. Directories

`Directory`: small objects as ordinary files, each replaced atomically and durably.

| Item | Description |
|---|---|
| `Directory::open(path, create) -> Result<Directory>` | Opens (or creates) a directory with default trust, and tries a directory flush. If that fails, `replace` and `remove` are refused before any write (`Unsupported(DirectoryFlush)` or `Io(SyncDir)`); `read` still works. |
| `Directory::open_with(path, create, Trust)` | With explicit trust inputs. |
| `Directory::open_with_options(path, create, Trust, &DirectoryOptions)` | With options too. `DirectoryOptions` (`#[non_exhaustive]`; `new()`, `Default`, `with_open_budget(n)`): `open_budget`, the files `read` keeps open (default 64); 0 is refused `NotWritten(InvalidOptions)` before anything is opened. |
| `with_max_object(u64) -> Directory`, `max_object()`, `Directory::DEFAULT_MAX_OBJECT` | The largest object the handle writes or reads (default 16 MiB): a larger `replace` is refused `NotWritten(TooLarge)` before anything is written, a longer file by `read` before anything is allocated. |
| `replace(name, &[u8]) -> Result<()>` | Temporary file, exact length, flush, rename over the target, directory flush. The file holds the old or the new bytes after any crash. One replace at a time in a directory, across handles and processes (the `.sio-lock` file): another fails `Locked` with nothing written; a file system that cannot lock gives `Io(Lock)`. Names that could resolve to another file are refused (`NotWritten(InvalidName)`, also in `read` and `remove`): longer than 247 bytes, ending in `.` or a space, shaped like a Windows short name, a Windows device name, or the directory's own `.sio-lock` or `*.sio-tmp` (compared as a case-insensitive file system compares names: case folded, characters a file system may take for ASCII folded to it (`ſ`, `ı`, Kelvin `K`, fullwidth forms U+FF01 to U+FF5E, the one dot leader U+2024, the small full stop U+FE52 and the small hyphen-minus U+FE63), ignorable code points dropped). |
| `replace_batch(&[(&str, &[u8])]) -> Result<(), BatchError>` | Replaces many files with one directory flush: every new file written, set to its exact length and flushed, then every rename in the batch's order, then one directory flush. Each file holds its old or its new bytes after any crash, but the batch is **not atomic across files**: a crash may leave some renamed and some not. `Ok` means every file holds its new bytes durably; an empty batch writes nothing (on a poisoned handle it returns `Poisoned`). The renames are durable only with the final flush, so their order does not survive a crash: write a pointer file with its own `replace` after the batch. Refused before anything is written: a name `replace` refuses, a name given twice (compared folded, as for reserved names, and then with each character's uppercase lowercased, so `ς` and `σ`, and `ß` and `ss` even on a case-sensitive file system, are one name: `NotWritten(InvalidOptions)`; two spellings under Unicode normalization are not detected, and on a file system that takes them for one file that file ends whole with one item's bytes and the handle may poison), an item longer than `max_object()`. Holds the lock and this handle's change mutex for the whole batch, as `replace` does. Open files: one per item until its rename where the platform renames by handle (Windows); where it renames by name (Linux, macOS, `Platform::renames_by_name`) each new file is closed once flushed. `BatchError` (`#[non_exhaustive]`; `error`, `renamed`; converts into `Error`): the error, and how many of the batch's first items were renamed (0 for every failure before the first rename, no target touched); with an error from item `renamed`'s own rename, that one may or may not have been. A failed or short write completion, a failed length update or flush of a new file, and any failure from the first rename on, return `DurabilityUnknown` and poison the handle; every other error (`Locked`, `Io(Open)` of an existing `.sio-lock`, `Io(Write)` from a refused submission, `Io(Create)`, `UnsafeDevice`, `Unverified`, `NoSpace`, `NotWritten(PoolExhausted)`, ...) has `renamed` 0 and no target touched. |
| `read(name) -> Result<Vec<u8>>` | Reads a whole file with direct I/O; `NotWritten(TooLarge)` for one longer than `max_object()`, nothing allocated. Keeps the file open for the next read, at most `open_budget` files, the least recently used closed first. A `replace`, `replace_batch` or `remove` through this handle drops the handle of every name that may be the same file (equal folded, or either name non-ASCII), and a read that opened the old file meanwhile never keeps it; a cached read makes no lookup by name. |
| `forget(name)` | Drops the handle `read` keeps for `name`, and for every name that may be the same file (equal folded, every non-ASCII name, and, for a non-ASCII `name`, every name): for a file changed through another handle or process, which the handle cannot see. A read in flight keeps its own handle. |
| `remove(name) -> Result<()>` | Unlinks, then flushes the directory. |
| `sync() -> Result<()>` | Flushes the directory. |
| `class()`, `decision()` | The device's class, once a file has been opened through the handle. |

A failure from the rename on (or of the new bytes' write or flush) returns `DurabilityUnknown` and poisons the handle.

Reads of one handle share its one queue, so they run one at a time; open more handles for parallel reads (each with its own cache, and changes through one not seen by another until `forget`).

---

## 7. Positions, tickets and receipts

None of these can be constructed outside store-io.

| Type | Methods |
|---|---|
| `RegionPos` | `offset()`, `region()`, `generation()` |
| `WriteTicket` | `pos()`, `end()` |
| `DurableReceipt` | `class()`, `label()`, `durable_through()`, `is_prefix()`, `covers(&WriteTicket)`, `data_synced()`, `untorn()`, `volume()`, `region()`, `generation()` |

`covers(&ticket)` is exact: a receipt proves a ticket's write durable when the write completed before the receipt's flush was issued, or (append regions) lies within the durable prefix. Receipts and tickets from different opens of a store never match.

---

## 8. Scans

`scan(from, visit)` on append and page regions calls `visit` with each `ScanItem` in region order:

| `ScanItem` | Meaning |
|---|---|
| `Data { offset, bytes }` | Bytes read at region offset `offset`. |
| `Unreadable { start, end }` | The device could not read these whole sectors (the device's logical blocks where the probe knows them, else store blocks); the scan continues after them. |

`visit` returns `ControlFlow::Continue(())` or `ControlFlow::Break(())`. `ScanSummary` reports `end` (one past the last byte delivered), `unreadable` (bytes reported unreadable) and `stopped`. Scans use direct I/O with up to eight reads in flight, and work on read-only and poisoned stores.

A caller's `scan` is a background call (I/O class `Background`): it reads in `background_io` pieces, each admitted against the device's pacing while its commits are active, which limits its effect on them. `scan_with(from, ScanOptions::default().class(IoClass::Read), visit)` reads as a foreground read instead: whole chunks (`max_io`), unpaced, for a scan its caller waits on (a recovery at open, say). It competes with commits unpaced, so their latency may rise while it runs (G19 bounds background work only). Either class holds its buffers under the pool's background cap, so half of each buffer class stays for commits. Any other class is refused `NotWritten(InvalidOptions)` before any I/O.

---

## 9. Space

| Item | Description |
|---|---|
| `store.reserve(bytes, tag) -> Result<Reservation>` | Checks the tag's cap and grows the container so provisioning from the reservation cannot run out of space. The only `NoSpace` site; never poisons. |
| `reservation.provision_append_region(name, bytes)`, `provision_page_region`, `provision_slot` | Provisions from the reservation. |
| `reservation.tag()`, `remaining()` | The tag; bytes still reserved. The rest returns when dropped. |
| `store.set_cap(tag, Option<u64>)` | A tag's hard cap on its regions plus reservations (in memory). |
| `store.extent_of(bytes) -> Option<u64>` | A region's footprint: data rounded to a block, plus two header blocks. |
| `store.space() -> SpaceReport` | `container`, `regions`, `released`, `reserved`, and `tags: Vec<TagSpace>` (`tag`, `logical`, `physical`, `reserved`, `cap`). |

---

## 10. Device evidence and trust

| Item | Description |
|---|---|
| `probe(dir) -> Result<Probe>` | The `Evidence` and `ClassDecision` for the device under an existing directory (creates and removes a small temporary file). |
| `copy_store(from, to, CopyOptions) -> Result<CopyReport>` | Copies a store (format 1 or 2) into a new format-2 store in `to`: the source opened read-only, every region recreated with its attributes and data, built under `COPYING`, closed cleanly (a failed close fails the copy), its source stamp `store.sio.source` written durably beside it (what a swap compares: [FORMAT Part IV](FORMAT.md#part-iv-the-source-stamp-storesiosource)), and renamed into place only when whole and durable (`to`'s `COPY_LOCK` held throughout). A stamp left with no temporary store is a swap not finished: `NotWritten(SwapPending)`. `CopyOptions::store` holds the target's `StoreOptions` (trust among them). `CopyOptions::accept_stale_pages` copies a source with a stale or lost table page or unusable entries instead of refusing it: a stale page's regions in full. `CopyReport` has `regions`, `bytes`, `source_format`, and, for such a copy, `omitted`, `lost_pages`, `stale_pages`, `verified_up_to` and `superseded` (what the copy cannot vouch for: [GUIDE §15](GUIDE.md#15-a-damaged-region-table-the-three-ways-out)). |
| `swap_into(copy_dir, source_dir, expect: Option<&CopyReport>, accept_losses) -> Result<SwapReport>` | Puts the copy in `copy_dir` (made by `copy_store` from the store in `source_dir`) in its source's place, in one rename, only if neither store changed since the copy (its stamp compared: [FORMAT Part IV](FORMAT.md#part-iv-the-source-stamp-storesiosource)), else `NotWritten(SourceChanged)` with nothing moved. The source's directory synced first, then the copy's, then the stamp removed; run again after a crash, it finishes (`SwapReport::resumed`). `Locked` while a writer holds the source, anyone holds the copy, or another swap (`SWAP_LOCK`, `store.sio.swap-lock` in the source's directory) or copy (`COPY_LOCK`) runs there; readers of the source keep the old store. `NotWritten(NoStamp)` without a stamp, `NotWritten(LossyCopy)` for losses not accepted (`SwapReport::losses`), `Unsupported(Platform)` across file systems. The swapped store has the copy's volume id. `CopyReport::losses()` gives a report's counts as the stamp records them (`CopyLosses`). |
| `DurabilityClass` | `PowerSafe`, `FlushRequired`, `Unverified`, `Unsafe`. |
| `ReceiptLabel` | `Evidence`, `Certified(id)`, `Attested(id)`, `Overridden(reasons)`. |
| `ClassDecision` | `class`, `label`, `durable_open: DurableOpen` (`Allowed`, `Overridden`, `RefusedUnsafe`, `RefusedUnverified`), `reasons: ReasonSet`, `missing: MissingSet`, `power_safe_candidate`. |
| `Trust` | `certificate`, `attestation` (`Option<CertId>`), `override_refusal: bool`. |
| `Evidence` | Device facts (model, firmware, bus, write cache, FUA, power protection, block sizes, atomic-write fields), file-system facts (kind, mount options, direct-I/O alignment, flush support), the storage stack, hypervisor, privilege, kernel, and what was missing. |

---

## 11. Errors

`Error` (with `Result<T>`) is one enum with a plain-English `Display`:

| Variant | Meaning |
|---|---|
| `NotWritten { cause: NotWrittenCause, ctx }` | Refused before reaching the device; media untouched. Causes include `Misaligned`, `OutOfBounds`, `ForeignPosition`, `SameDevice`, `StaleGeneration`, `PoolExhausted`, `NotReady`, `RegionFull`, `Empty`, `TooLarge`, `InvalidName`, `ReadOnly`, `QueueFull`, `NotPositioned`, `Overlap`, `NotPrefix`, `SwapPending`, `SourceChanged`, `NoStamp`, `LossyCopy`, `RollbackPending` (a shadow region with a rollback reported refuses commits until `accept_rollback`). |
| `DurabilityUnknown { op, raw, ctx }` | Failed after submission; the domain is now poisoned. |
| `Poisoned { first }` | An earlier failure poisoned the domain. |
| `NoSpace { tag, ctx }` | A reservation or provisioning ran out of space or quota; nothing poisoned. |
| `Corruption { kind, ctx }` | `MediaError`, `HeaderCrc`, `IdentityMismatch`, `Metadata`, `Fork`, `Truncated` (the container is shorter than its metadata says). |
| `UnsafeDevice { reasons }`, `Unverified { missing, reasons }` | The device was refused. |
| `Unsupported { what }` | A capability the platform lacks; or (`FormatVersion`) a newer on-disk format, or a format-1 store opened for writing (copy it with `copy_store`). |
| `Fenced { stale }`, `Locked` | Ownership: a newer owner exists (never returned today: ownership is the OS lock with the acquire barrier, which no newer owner passes while a handle holds the store, D-049; reserved until the 1.0 API freeze); another holder has the lock (another handle, in this or another process, holds the store, or another handle or process is replacing in a directory). |
| `NotFound { what }`, `AlreadyExists { what }` | Store, region or slot lookups. `NotFound` means no such name exists in the store at all. |
| `Io { op, raw, ctx }` | A setup or metadata failure; durable data unaffected. |

`ErrorContext` names the region and byte range where known; `OsError` keeps the raw errno, Win32 or NTSTATUS code. `Error` is at most 64 bytes.

---

## 12. The engine and platforms

- `store_io::engine` is the generic engine (`engine::Store<P>` and friends) over any `Platform`, including the deterministic simulator used by store-io's own tests.
- `NativePlatform` is `store_io_win::WinPlatform` on Windows and `store_io_posix::PosixPlatform` on Linux and macOS. On macOS the store's class needs an internal device (DiskArbitration and IOKit; `DeviceNotInternal` otherwise), every flush is `F_FULLFSYNC`, and nothing is power-safe ([Platforms](./PLATFORMS.md), section 5). On other targets only the shared types compile.
- The engine layer: `Store::submitter(SubmitterConfig)` returns a `Submitter`, which keeps many operations in flight from one thread with owned buffers and completion tags ([GUIDE section 13](GUIDE.md#13-many-operations-from-one-thread-the-submitter)). Its types are in `store_io::submit`:
  - `SubmitterConfig`, `MAX_DEPTH`;
  - `WriteMode` (`Plain`, `Durable`);
  - `Completion` (tag, buffer, outcome), `Completions`, `Done` (`Written`, `Read`, `Synced`, `Flushed`), `Written` (ticket and receipt), `Rejected` (error and buffer);
  - `IoBuf`, `Wake`, `Waker`.
- Methods:
  - Submission: `take_buf`, `max_buf`, `append`, `write`, `append_after`, `write_after` (dependent writes, checked as the blocking ones; refused with the buffer), `read_append`, `read_page`.
  - Barriers: `barrier(&ticket, tag)`, `barrier_all(tag)`.
  - Completions: `reap`, `wait(min)`, `in_flight`, `waker`.
- NUMA (PLANNING R5.11): `Platform::set_thread_node(node) -> Option<RawResult<()>>` (provided, default `None`) restricts the calling thread to a node's CPUs (Linux and Windows backends; the simulator records the calls, `World::set_thread_node_result` and `World::thread_node_calls`); `store_io_buf::BufPool::with_placement(&PoolConfig, &Placement)` (`Placement::on_node`, `with_registrar`, `#[non_exhaustive]`) places a pool's arena and registers it, `BufPool::binding() -> NodeBinding` (`NotAsked`, `Placed(node)`, `Unsupported`, `Failed { node, code }`) says how; `Arena::placed(len, node)` and `Arena::binding` at the arena level.
- `LinuxTier`, `IoPath` and `IoInterface` (`IoUring`, `Synchronous`, `Iocp`, `Simulator`, `Other`) describe the kernel interface a store uses; `store_io::io_uring_fallbacks()` (Linux) counts operations the io_uring tier finished with a blocking call.

---

## 13. The `store-io` tool

Built with the `cli` feature (`cargo install store-io --features cli`):

```text
store-io probe <dir>    evidence and durability class of <dir>'s device
store-io info <store>   a store's report, regions and space (read-only)
store-io copy [--override-refusal] [--accept-stale-pages] <old> <new>
                        copy the store in <old> into a new format-2 store in <new>
                        (--accept-stale-pages: a damaged table copied as far as it
                        can be; exit status 3 when it lists what it could not vouch for)
store-io swap [--accept-losses] <copy> <store>
                        put the copy in <copy> in <store>'s place, if neither changed
                        since the copy (run again to finish one a crash stopped)
```

---

## 14. Stores on several devices

`StoreSet`: stores (one per device, opened as usual) made durable together, one flush per store, the flushes in parallel. No format change and no lock across stores: each keeps its own flush thread, poison and receipts. See [GUIDE section 17](GUIDE.md#17-durable-together-across-devices-storeset).

| Item | Description |
|---|---|
| `StoreSet::new(stores) -> Result<StoreSet>` | Writable stores (the caller keeps its handles; stores on one device are allowed, and flushed separately). Refused: the same open store twice, or two stores with one volume id (a container copied by another tool), `NotWritten(Overlap)`; a read-only store `NotWritten(ReadOnly)`; more than `MAX_SET_STORES` (65,536) `NotWritten(InvalidOptions)`. |
| `len()`, `is_empty()`, `iter()`, `set[i]` | The stores, in set order, as engine stores (`store_io::engine::Store<NativePlatform>`, what a `Store` derefs to). |
| `barrier(&[&WriteTicket]) -> Result<Vec<DurableReceipt>>` | Every ticket made durable, each store flushed at most once (none for a power-safe store unless a region forces data sync, or where a finished flush already covers it), every store flushed even if one fails; the first failing ticket's error. |
| `barrier_each(&[&WriteTicket]) -> Result<Vec<Result<DurableReceipt>>>` | One result per ticket, for a quorum: a store's failure is its own. The outer error only for a ticket of no store in the set (`NotWritten(ForeignPosition)`, nothing flushed); per ticket `NotReady` (released), `StaleGeneration` (recycled), `Poisoned`, `DurabilityUnknown` (a store whose flush failed on its flush thread may answer `Poisoned`, the failed flush as its first cause). |
| `distinct(i, j) -> bool` | Whether stores `i` and `j` share no physical device, read afresh (false when either identity is incomplete). |
| `ditto(&[&AppendRegion], bytes) -> Result<Vec<Result<WriteTicket>>>` | One copy of `bytes` appended to each region (API-10), each on its own device: one result per copy, in the order named; the copies written one after another in set order, one lane at a time; a copy's failure is its store's. Make them durable with `barrier`. Refused before any write: a region of no store in the set `NotWritten(ForeignPosition)`; any pair of the regions' stores not known to be on distinct devices (one store twice, an incomplete identity) `NotWritten(SameDevice)`. |
| `ditto_pages(&[(&PageRegion, RegionPos)], bytes)` | `ditto` for pages, each copy at its position. |
| `append_after(&AppendRegion, &deps, bytes)`, `write_after(&PageRegion, &deps, pos, bytes)` | Dependent writes with dependencies on any store of the set checked as the region's own store's are; a region of a store outside the set `NotWritten(ForeignPosition)`. |
| `stats() -> SetStats` | `barriers`; `stores` (stores waited on: each with a ticket that became ready, flushed or not); `sleeps` (waits for a flush thread's answer); `fallbacks` (stores flushed on the calling thread because no flush thread took them). |

A `Submitter` has `append_after_in(&set, &region, &deps, buf, mode, tag)` and `write_after_in(&set, &region, &deps, pos, buf, mode, tag)`: refused with the buffer unless its own store is in the set.

---

## 15. Shadow regions

A shadow region holds logical pages changed only by transactions: each commit writes its pages and tree pages to free physical pages, then a new root to the header slot not holding the root in use, so a crash leaves the old version or the new one, never a mix. Format 2 only. On-disk rules: [FORMAT section 22](FORMAT.md). How to use them: [GUIDE section 18](GUIDE.md#18-shadow-paging-transactions-on-pages).

### On `Store`

| Item | Description |
|---|---|
| `store.provision_shadow_region(name, pages) -> Result<ShadowRegion>` | Creates a shadow region of `pages` logical pages of the block size, with the default reserve. |
| `store.provision_shadow_region_with(name, ShadowOptions) -> Result<ShadowRegion>` | As above, as the options say. The whole extent is written with the store's fill pattern, made durable and verified; then both header slots get the first root (version 1, every page unwritten); then the table entry commits. A crash before that commit leaves no region. `NotWritten(InvalidOptions)` or `NotWritten(TooLarge)` for options the format refuses, `AlreadyExists` for a name any region holds (an unavailable one included), `Unsupported(FormatVersion)` in format 1. |
| `store.shadow_region(name) -> Result<ShadowRegion>` | Looks up a ready shadow region. `NotFound` for no such name (a page, append or slot region of that name included); `Corruption` naming the region when the table names it but the open could not use it. |
| `store.shadow_regions() -> Vec<String>` | Names of the ready shadow regions. |
| `store.unavailable_shadow_regions() -> Vec<UnavailableShadow>` | Shadow regions the table names that open could not use, each with its name, id and reason (`Unavailable`). Listed apart from `unavailable_regions`, whose kind cannot name a shadow region in 0.6. Their names stay reserved; `repair_unavailable(id)` releases one (`Repair::ShadowEntryReleased`). |

### `ShadowOptions`

| Item | Description |
|---|---|
| `ShadowOptions::new(pages)` | `pages` logical pages (at least 1) of the store's block size, default reserve. |
| `.pages(n)`, `.page_size(bytes)`, `.reserve(n)` | Builder methods. `page_size`: a power of two from the block size up to the store's largest single write (`max_io`), so a page is one device write. `reserve`: spare physical pages beyond the logical and tree pages; default twice `pages`, which lets one commit rewrite every page. Fewer is allowed down to the format's least, which always leaves room for a one-page commit. |
| `.pages_count()`, `.page_size_bytes()`, `.reserve_pages()` | What was asked for. |

The physical pages are `N = max(pages + reserve + 3(M + D), 2(pages + M + D) + 3)`, where M and D are the map and directory pages: about three times `pages` by default.

### `ShadowRegion`

| Item | Description |
|---|---|
| `name()`, `generation()`, `pages()`, `page_size()`, `physical()` | The region's name, generation, logical pages, page size in bytes and physical pages. |
| `version() -> u64` | The version of the root in use: the last commit, or the root a rollback serves. |
| `rollback() -> Option<ShadowRollback>` | The rollback the open reported that no accept has cleared. While there is one, commits are refused (`RollbackPending`) and reads serve the root in use. |
| `is_read_only() -> bool` | The region refuses writes for a reason of its own: its table page is not confirmed, it is possibly superseded, or a header slot shows a `ro_compat_flags` bit this version does not know. |
| `oldest_snapshot() -> Option<u64>` | The oldest version a live snapshot holds: the pages it reaches are not reused while it lives. |
| `free_pages() -> u32` | Physical pages free now. |
| `snapshot() -> Result<ShadowSnapshot>` | Holds the version in use for reading. Allowed while a rollback is reported and on a read-only region or store. |
| `begin() -> Result<ShadowTransaction>` | Begins a transaction on the version in use. One transaction per region at a time (`NotWritten(Overlap)` for a second); `RollbackPending` while a rollback is reported; `ReadOnly` on a read-only store or region. |
| `accept_rollback() -> Result<u64>` | Gives up what the reported rollback lost and returns the stamp, the version now in use (at least two above the root served, and above the number the loss names). The region is read and judged again first: `NotWritten(SourceChanged)` if it no longer judges as reported. Then two durable header writes. `NotWritten(InvalidOptions)` when no rollback is reported. Records `Repair::ShadowRollbackAccepted`. If the second write is refused before it reaches the device, the first alone is the accept (its slot is the root used) and the call returns `Ok`. |
| `release(self) -> Result<()>` | Releases the region: its header marked released (the root kept) and its table entry removed; its space becomes free. `NotWritten(Overlap)` while a transaction or snapshot of it lives. Allowed while a rollback is reported (the rollback goes with the region). |

### `ShadowTransaction`

| Item | Description |
|---|---|
| `base_version() -> u64` | The version it began on. |
| `write(page, &[u8]) -> Result<()>` | Writes one whole logical page, copy-on-write into a free physical page. Room for the commit is taken with each write (the data page, and the page's map and directory pages the first time they are touched): `NotWritten(RegionFull)` when the region has too few free pages, with nothing taken and the transaction still usable. |
| `read(page, &mut [u8]) -> Result<()>` | Reads a page as the transaction sees it: its own write if it made one, else the base version's page. |
| `commit(self, root) -> Result<ShadowCommit>` | Commits with the caller's root bytes and no log position. |
| `commit_at(self, root, log_position) -> Result<ShadowCommit>` | Commits with the caller's root bytes and log position (after a rollback, a snapshot of the served version gives its position: replay your log from there). Durable when it returns: every page written, then flushed, then the new root written durably. A failure before the root's write reaches the device changes nothing; after it, `DurabilityUnknown` (the store is poisoned; the next open finds the base version or the new one). |
| `Drop` | Uncommitted, its pages go back. |

`ShadowCommit { version, receipt }`: the version committed and its `DurableReceipt`.

### `ShadowSnapshot`

| Item | Description |
|---|---|
| `version() -> u64` | The version held. |
| `root() -> &[u8]`, `log_position() -> Option<u64>` | The caller's root bytes and log position of that version's commit. |
| `read(page, &mut [u8]) -> Result<()>` | Reads one logical page (exactly one page long). A page never written reads as zeros. Every tree page and the data page are checked against the CRC their parent holds: `Corruption(Metadata)` when one fails, `Corruption(MediaError)` when one cannot be read, naming the logical pages left unread; on any error after the argument checks, `out` is zeroed. |
| `Drop` | Lets the version's pages go. |

### Reports

| Item | Description |
|---|---|
| `ShadowRollback { name, id, version, loss, cause }` | A rollback an open reported: the version served, what it gave up and why. `Display` prints it. Listed in `MetadataReport::shadow_rollbacks` (never truncated) and by `ShadowRegion::rollback`. |
| `ShadowLoss` | `Lost { version }` (a later root is lost; its version, or one above the root served when it did not decode, a lower bound), `PossiblyLost { version }` (the other slot's age is unknown: that version may be lost), `NoneLost` (a copy of the root is damaged, no commit lost). |
| `ShadowCause` | `UncleanStop` (the store was not closed cleanly and the damaged slot is the last write of the open that stopped: most often a commit torn in flight, never acknowledged; a likely cause, not a proof) or `Decayed` (anything else: treat the lost root as acknowledged). |
| `UnavailableShadow { name, id, reason }` | A shadow region open could not use. Listed in `StoreReport::unavailable_shadow` and by `unavailable_shadow_regions`. |
| `Repair::ShadowEntryReleased { region }`, `Repair::ShadowRollbackAccepted { rollback }` | What `repair_unavailable` and `accept_rollback` did, in `store.repairs()`. |

### Limits in 0.6

`copy_store` copies a shadow region from its root in use (the copied tree is checked before the target's region exists), its slots fresh (compatibility flags 0: a feature this release does not know is not carried, and the copy is writable), and refuses one with a rollback reported, with or without `accept_stale_pages`: accept it first. `copy_store_shared` never clones a shadow region's blocks: with `ShareBlocks::Require` it is refused before the target is created (`NotWritten(NotReady)`, naming the region, before the clone checks: also where `Unsupported { what: Clone }` would follow), otherwise the region is copied by bytes. Export never carries a shadow region: `export` (every region) refuses a store holding one, and `export_with` refuses a selection naming one (`NotWritten(NotReady)`, naming the region); a selection without one exports as usual. `RegionKind` has no shadow variant in 0.6: shadow regions have their own lookups and lists above.

---

<div align="center"><sub>Apache-2.0 OR MIT &middot; &copy; 2026 James Gober</sub></div>
