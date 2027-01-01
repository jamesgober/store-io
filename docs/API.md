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
16. [Background I/O and pacing](#16-background-io-and-pacing)
17. [Read streams and prefetch](#17-read-streams-and-prefetch)
18. [Export and import](#18-export-and-import)
19. [Copies that share blocks](#19-copies-that-share-blocks)
20. [What may grow](#20-what-may-grow)
21. [The report, field by field](#21-the-report-field-by-field)
22. [The observer](#22-the-observer)

Every call blocks until its I/O is done (the `Submitter`, read streams and exports keep I/O in flight within or between calls). Handles (`Store`, regions, slots) are cheap to clone and safe to share between threads.

---

## 1. Opening stores

### `Store`

| Item | Description |
|---|---|
| `Store::create(path, StoreOptions) -> Result<Store>` | Creates a store in `path` (a directory of its own; created if needed). Probes the device and refuses unsafe or unverified devices unless the options' `trust` says otherwise. |
| `Store::open(path) -> Result<Store>` | Opens an existing store for writing with default options. Takes the ownership lock, flushes whatever a dead owner left in the device cache, and verifies every region against its header. A store of container format 1 (made before 0.5) is refused (`Unsupported(FormatVersion)`) before anything is written: open it read-only, or copy it to format 2 with `copy_store`. |
| `Store::open_with(path, StoreOptions) -> Result<Store>` | As `open`, with explicit options. |
| `Store::open_readonly(path) -> Result<Store>` | Opens for reading and recovery with one handle that has no write rights, so it works on a read-only mount or a write-protected copy; nothing on disk changes. Takes the shared form of the ownership lock: other readers may open the store at the same time, and no writer runs meanwhile. |
| `Store::open_readonly_with(path, StoreOptions) -> Result<Store>` | As `open_readonly`, with explicit options. |
| `store.engine() -> &store_io::engine::Store<NativePlatform>` | The engine store underneath, for code written on the engine crate. With the feature `engine`, outside the promise (section 20). |
| `store.append_region(name)` / `page_region(name)` / `slot(name)` | Looks up an existing region or slot. Never creates one. A name the region table holds but open could not use returns `Corruption` naming the region (`Truncated`, `HeaderCrc` or `Metadata`), never `NotFound`; `NotFound` also where the name is a region of another kind. |
| `store.unavailable_regions() -> Vec<UnavailableRegion>` | Regions the region table names that open could not use, each with its name, id, kind and reason (`Unavailable`): the container is too short, neither header copy is valid, the header holds impossible values, belongs to another region, or says released. Empty for a healthy store. Their names stay reserved. Live: a repair removes its entry. |
| `store.frozen() -> bool` | Allocation frozen: a table page is stale or lost (format 2). No provisioning, growth (within the capacity too), release or repair until no page is (`accept_page_rollback`), or copy the store (`copy_store` with `accept_stale_pages`). |
| `store.release_unavailable(id) -> Result<()>` | Releases an unavailable region's table entry (format 2, not frozen; an entry of an unknown kind too, by id). Its page is rewritten without it; its space becomes free where no other region uses it, its name reusable; its bytes are not touched. `NotWritten(Overlap)` (naming the region) for an entry another verdict of the open rests on; `NotWritten(Frozen)` while its page cannot be rewritten (not confirmed, or holding an entry newer than its own last write). See [GUIDE §15](GUIDE.md#15-a-damaged-region-table-the-three-ways-out). It gives the region up, of whatever kind (`UnavailableRegion::kind`, `RegionKind::Shadow` among them): decide for each. |
| `store.accept_page_rollback(pages) -> Result<()>` | Accepts stale table pages as their older copies (format 2): each rewritten over its damaged copy and read back, its newest commit given up. Every page is checked first (a lost page: `NotWritten(NotReady)`; a page holding an entry newer than its last write: `NotWritten(Frozen)`). Regions become writable (not a possibly superseded one, or one with a header feature this version may not write) and allocation unfreezes once no page is stale or lost. A failure after the rewrite poisons the store (the next open decides the page). |
| `store.repairs() -> Vec<Repair>` | What this handle's repairs and accepts did (`EntryReleased`, `InvalidEntryReleased`, `PageAccepted`, and for shadow regions `ShadowRollbackAccepted`), for your own log; store-io prints nothing. `store.report()` stays what the open found. |
| `store.provision_append_region(name, bytes)` | Creates an append region with at least `bytes` of data area, writing and verifying every block first. |
| `store.provision_page_region(name, bytes)` | Creates a page region likewise. |
| `store.provision_slot(name)` | Creates a small-object slot. |
| `store.provision_append_region_with(name, RegionOptions)`, `provision_page_region_with` | As the size-only calls, as `RegionOptions` say: `with_size(bytes)` and (format 2) `with_max_size(bytes)`, the most the region may ever grow to, placed as one extent of that capacity (its space held from the start, charged to its tag) so it grows within it with no new space (past it, `NoSpace(RegionLimit)`; without a cap a region grows by new extents while the container has room); `size()`, `max_size()`, `validate()` (`NotWritten(InvalidOptions)` for a cap below the size). A cap in format 1 is `Unsupported`. Also on a `Reservation`. |
| `store.provision_append_region_default(name)`, `provision_page_region_default` | With `StoreOptions::region_defaults`; `NotWritten(InvalidOptions)` when the store has none. Also on a `Reservation`. |
| `store.regions() -> Vec<RegionEntry>` | The ready regions: each one's `name` and `kind` (`Append`, `Page`, `Slot`, `Shadow`; both types `#[non_exhaustive]`). |
| `store.report() -> &StoreReport` | The evidence, class decision, block size, table capacity, volume id, owner generation, unavailable regions; `metadata` (`MetadataReport`; of a format-1 store only its retried reads): clean close, stale and lost pages, the volume record stale, the heal, the freeze, why read-only, retried reads, `shadow_rollbacks` (every shadow rollback the open reported, [section 15](#15-shadow-regions)), and `damaged_slots`, every candidate and damaged slot of the volume record and the pages (`DamagedSlot`: the pair, slot A or B, and `SlotDamage::Older`, `InFlight` or `Damage`). `Display` prints a readable report, `to_json` one for a program ([section 21](#the-report-as-json)). |
| `store.space() -> SpaceReport` | See [Space](#9-space). |
| `store.reserve_for(tag, bytes)`, `set_cap(tag, cap)`, `extent_of(bytes)` | See [Space](#9-space). |
| `store.observe() -> Snapshot` | Event counters (writes, bytes, reads, barriers, flushes, split writes, refused writes, media errors, dependency receipts of dependent writes) and sampled latency histograms per stage (write, read, barrier, flush, slot commit, provisioning). Writes, reads and barriers are the data path (metadata writes are not counted); media errors are counted once per unreadable range reported. Recorded only with the `observe` feature, which is off by default and costs nothing when off; on, 18.5 ns per durable write on one thread and about 20.7 ns with every core busy [measured, harness `observe-cost`]. All zeros without it. The types are in `store_io::observe`. |
| `store.oldest_outstanding() -> Option<Outstanding>` | The oldest operation still in flight on the store's queues: its age and whether it is a device flush. For a watchdog the caller owns (store-io keeps no timer): poll it, and call `store.poison()` when the age passes your deadline. The age counts from the first call that saw the operation, and restarts when a queue's oldest operation completes, so it is a lower bound within one poll interval, and a long but progressing job (a large provisioning) never looks hung. Covered: the store's shared queues, its parallel queues and its flush lane, and the one-piece writes and barrier flushes an inline platform (Linux, macOS) makes without a queue, each under a busy mark of its own (D-184). An operation counts until its completion is taken off its queue: one a `Submitter`'s owner has not collected yet, or a read stream's that nobody drives, ages although the device answered, so reap them before you judge the age. Not covered: whole-file flushes during provisioning, directory syncs, and `Directory`. The I/O path pays a busy mark per queue, on a cache line of its own (about 1-2 ns per operation and one plain store per completion; a write or flush made without a queue, one compare-and-swap and one release store, the write's buffer included when it fits its slot's); the call reads a coarse clock once. |
| `store.submit_pool_threads() -> Option<usize>` | Worker threads in the submit pool that runs this store's multi-write page batches and large reads concurrently (Linux synchronous tier), once this store's first such call has started its parallel queues; `None` before that, if they could not be started, and on backends that need no pool. |
| `store.poisoned() -> Option<FirstCause>` | The failure that poisoned the store, if any: every later write and barrier fails with `Poisoned`. A cheap check for a health probe. |
| `store.health() -> HealthReport` | Asks the drive for its health now, waits for the answer, and says what is known: `state` (`HealthState`: `NotNeeded` for any store but a `PowerSafe` one, `Good`, `Unknown`, `BackupFailed`), `last_good` (how long ago the last good answer was asked for), `unread` (`HealthUnread`, why the last look said nothing) and `durable` (a `DurableEnd`, `region` and `end`, for each append region: how far it was durable at the last good answer). A `PowerSafe` store asks by itself while it is written to ([Durability](./DURABILITY.md), section 11); a drive that does not answer holds this call, and the first durable write after a pause of a minute. |
| `store.qos() -> QosReport`, `store.commit_hold() -> CommitHold` | The device pacing now, and a hold that keeps the device's commits active; see [Background I/O and pacing](#16-background-io-and-pacing). |
| `store.prefetch(&[StreamRange], StreamOptions) -> Result<ReadStream>` | Several regions' ranges as one read stream; see [Read streams](#17-read-streams-and-prefetch). |
| `store.export(&mut dyn ExportSink)`, `export_with(sink, ExportOptions)` | The store pushed to a sink in order; see [Export and import](#18-export-and-import). |
| `store.unshare() -> Result<UnshareReport>` | Blocks of its own where the container shares them; see [Copies that share blocks](#19-copies-that-share-blocks). |
| `store.domain_stats() -> DomainStats` | Flushes issued, barriers that joined another's flush, barriers that led one, and receipts returned without a barrier because the target was already durable (`already_durable`). |
| `store.poison()` | Poisons the device's barrier domain on purpose: every later write and barrier fails. |
| `store.volume() -> VolumeId` | The store's identity. |

Names are 1 to 24 bytes with no NUL.

### `StoreOptions`

`#[non_exhaustive]`: start from `StoreOptions::default()` and set what differs, with `with_<field>(value)` (one for each field; an `Option` field takes the value itself) or by assigning a field.

| Field | Default | Meaning |
|---|---|---|
| `trust: Trust` | none | Attestation and override inputs to the class decision, and what to do in a synced folder. |
| `block_size: Option<u32>` | device's | Minimum block size; the device may require more. |
| `log2_table_slot: u8` | 14 | Region-table slot size as a power of two, 12 to 16, and as large as a block where that is larger: a value outside is used as the nearest inside and told in `StoreReport::adjusted`; from 1.0 on it is refused (a 16 KiB table page holds 169 regions; the table holds 65,536 by default). |
| `max_io: usize` | 1 MiB | Largest single I/O of the blocking calls, and the batch buffer size. 128 KiB to 1 GiB, rounded up to a power of two: a value outside is used as the nearest inside and told in `StoreReport::adjusted`; from 1.0 on it is refused. |
| `max_write: usize` | 4 MiB | Largest single submitter operation: one buffer, one OS write or read (rounded up to a power of two, at most 1 GiB). |
| `large_buffers: u32` | 8 | Pool buffers of `max_write` bytes (0: the submitter's largest operation is `max_io`; at most 16,777,215). |
| `buffers_per_class: u32` | 64 | Pooled buffers per size class (4 to 16,777,215). |
| `queues: usize` | CPU count (0) | I/O queues shared by blocking calls. |
| `queue_depth: u32` | 64 | Operations in flight per queue, at least 1. |
| `submit_pool_threads: u32` | CPU count, at most 32 (0) | Worker threads of the submit pool that runs a page batch's writes and a large read's pieces concurrently on the Linux synchronous tier. Shared by every store on one platform and sized by the first of them that uses it, at most 256; each store opened through the simple API has a platform, and so a pool, of its own. At 0, an export's reads and the writes of a `FileSink` or `StoreSink` on a RAM-backed device run on one pool for the whole process, one worker per CPU, so a source and its sink share it (D-195). Other backends ignore it. |
| `append_window: u64` | 16 MiB | Bytes an append may start ahead of the oldest incomplete one on its region (in blocks, rounded down to a power of two, or the region rounded up when it is smaller; 2 to 2^20 of them; 8 bytes of memory per block per append region). |
| `keyed_fill: bool` | `false` | Fill new regions with a keyed incompressible pattern instead of zeros. |
| `register_file: bool` | `true` | Linux io_uring: register a read-only twin of the container with each `Submitter`'s ring as a direct descriptor, used by reads (D-078, D-107). Best effort; what registered is in `Store::io_path()`. Buffers are never registered (D-107). |
| `linux_tier: LinuxTier` | `Auto` | Linux only. `Auto`: io_uring where the kernel accepts store-io's rings, else the synchronous tier. `Uring`: io_uring or the store is not created. `Sync`: one blocking system call per operation. The choice and its reason are `StoreReport::io` ([PLATFORMS](PLATFORMS.md#the-io-queue)). |
| `flushes_in_flight: u8` | 1 | Flushes the store runs at once (1 to 4, D-124), for drives that execute flushes in parallel (NVMe; not yet measured on one): each on a handle and queue of its own, so each reports its own failures, and a receipt still needs every flush up to its own to have succeeded. Platforms that cannot keep flush failures per handle run one; the number run is in `StoreReport::flushes_in_flight`. Measure before raising it: at eight writers 2 and 4 gained nothing on a memory-backed device and lost on a virtual disk. |
| `region_defaults: Option<RegionOptions>` | none | The options the `provision_{append,page}_region_default` calls use (none: those calls are refused). An open-time choice, never stored; checked when used. |
| `background_io: u32` | 256 KiB | The piece background work (scans, read streams, export, import, copies, unshare, background `Submitter`s) is split into (a copy's fill, an unshare, and on NTFS and ReFS an export's writes to `FileSink` take up to 1 MiB while commits are quiet): a multiple of 4096 from 4096 to 256 KiB. The store splits at the smaller of this and its largest I/O, in whole blocks; `QosReport::background_io` says what it uses ([section 16](#16-background-io-and-pacing)). |
| `background_unpaced: u32` | 16 | Background pieces in flight per background call while the device's commits are not active (1 to 64). Stores of one device take the smallest. |
| `background_pacing: bool` | `true` | Pace background work while the device's commits are active: one piece in flight per background call. Off for measurements such as G19's negative control; stores of one device pace together if any of them asks for it. |
| `commit_quiet: Duration` | 5 s | How long after a commit the device's commits count as active (at least 1 ms). Stores of one device take the largest. |
| `background_autotune: bool` | `false` | Opt-in auto-tuning of the device's background budget while commits are active, from windows of commit latency each compared with a window at the floor (1): up by one after three windows within 1.25x of the floor's p99, halved at once on one over 1.4x. Its bound, documented and not gated: commits may run at up to 1.4x the floor's latency while background work runs. On only if every store of the device asks for it. |
| `background_depth_max: u32` | 8 | Auto-tuning's ceiling (1 to 8), never more than `background_unpaced`. Stores of one device take the smallest. |
| `numa: NumaPolicy` | `Off` | Where the store places its pool and flush thread ([below](#numa-placement-and-the-registrar)); never fails a call, reported in `report().numa`. |
| `registrar: Option<Arc<dyn Registrar>>` | none | Told of every arena the store maps ([below](#numa-placement-and-the-registrar)). |

### NUMA placement and the registrar

NUMA placement (PLANNING R5.11) and a memory registrar (R5.12) are `StoreOptions` like the others, so a copy's target (`CopyOptions::store`) and an import's store (`ImportOptions::store`, `StoreSinkOptions::store`) are placed and registered as their own options ask. A copy's source never is.

| Item | Description |
|---|---|
| `StoreOptions::numa` | `NumaPolicy::Off` (default): nothing placed. `NumaPolicy::DeviceNode`: the store's pool on the NUMA node the device reports (`DeviceFacts::numa_node`), placed before anything touches it (Linux `mbind` with `MPOL_PREFERRED`: the node first, another only when it has no free page; Windows `VirtualAllocExNuma`), and the flush thread restricted to that node's CPUs (Linux `sched_setaffinity`; Windows the node's primary processor group). macOS places nothing (`Unsupported`). `#[non_exhaustive]`. |
| `StoreOptions::registrar` | Told of every arena the store maps (its pool, the short-lived pool an open reads the metadata with, its direct-write slots): `register(base, len)` once each, after the arena is mapped, placed and protected and before any buffer is used; `unregister(base, len)`, with the same range, before it is unmapped: when the last reference goes (the store's last handle and every buffer taken from it, so possibly on your own thread after the store closed; the metadata pool before `open` returns) and on every failure path of `create` and `open`. Both methods do nothing by default, cannot fail, and must not panic or call back into the store: a panic in `unregister` leaks the mapping (and aborts if the thread is already unwinding). Nothing for persistent memory. |
| `StoreReport::numa: NumaReport` | `policy`, `node` (the probe's), `arena` and `flush_thread()`, each a `NodePlacement`: `NotAsked`, `NoNode` (the device reports none), `NoThread` (read-only, a device that needs no flush, or no thread could start), `Unsupported`, `Placed { node }`, `Failed { node, code }` (the system refused; the store runs as without). A store asked to place starts its flush thread at create or open, so `flush_thread()` is decided before the call returns. Printed by the report's `Display` when asked. All `#[non_exhaustive]`. |
| `Registrar` | `store_io::Registrar` (from `store-io-buf`): `Send + Sync`, `register` and `unregister`, no-op defaults. |

On a one-node machine placement binds to the only node, which changes nothing: node 0 is placed, or reported `Unsupported`.

---

## 2. Append regions

`AppendRegion`: store-io picks each append's position; a written block is never written again.

| Item | Description |
|---|---|
| `name()`, `id()` | The region's name, and the id its positions, receipts and errors carry. |
| `append(&[u8]) -> Result<WriteTicket>` | Appends at least one byte, starting on a block boundary, zero-padded to the next. Returns once the write has completed; not yet durable. Any size: large data is written in pieces kept in flight together. |
| `sync_through(&WriteTicket) -> Result<DurableReceipt>` | Makes everything appended up to and including the ticket durable. |
| `append_durable(&[u8]) -> Result<(RegionPos, DurableReceipt)>` | `append` then `sync_through`. |
| `append_after(&[DurableReceipt], &[u8]) -> Result<WriteTicket>` | `append` for a record that points at durable bytes, given their receipts; see [GUIDE section 16](GUIDE.md#16-pointing-at-durable-bytes-dependent-writes). Refused before anything is reserved: `NotPrefix` (a receipt of an append region that is not a prefix receipt), `StaleGeneration` (its region recycled since, or an earlier open's receipt once an open since resumed its region below the receipt's end), `NotReady` (released), `NotPositioned` (an earlier open's receipt, its region not yet resumed). |
| `batch() -> AppendBatch` | A batch of appends; see [Batches](#4-batches). |
| `combining() -> Result<CombiningRegion>` | Claims the region for write combining; see [`CombiningRegion`](#combiningregion). On a region already claimed, another handle to the same tail. Refused `TooManyInFlight` while appends are in flight, or while a `recycle` or `release` it raced is under way (retry once they drain or it ends), `NotPositioned` before `resume_at` after a reopen. |
| `read(offset, &mut [u8]) -> Result<usize>` | Reads raw bytes at a block-aligned offset (any length). Copies from store-io's own aligned buffers (direct I/O needs aligned memory, and a read whose wait fails stays in flight, so it never targets your memory); `scan` lends those buffers, and a `Submitter`'s `read_append` reads into one you take with `take_buf`: no copy. |
| `scan(from, visit) -> Result<ScanSummary>` | Reads the region in order; see [Scans](#8-scans). |
| `scan_with(from, ScanOptions, visit) -> Result<ScanSummary>` | As `scan`, of the options' class: `Background` (the default) or `Read`; see [Scans](#8-scans). |
| `read_stream(range)`, `read_stream_with(range, StreamOptions)`, `stream_range(range)` | The durable prefix of `range` as a stream of owned chunks, several reads in flight; see [Read streams](#17-read-streams-and-prefetch). |
| `grow(new_size) -> Result<u64>` | Format 2: grows the data area to at least `new_size` (rounded up to the block): the new range filled, flushed and verified before one table page write commits the new size. Within the region's capacity nothing else moves; past it the region gains an extent. Positions and tickets taken before stay valid. `Unsupported` in format 1; `NoSpace` (`RegionLimit` past the cap, `Extents`, `Caller`, `Growth`); `NotWritten` (`TooLarge`, `ReadOnly`, `Frozen`, `NotReady`, `StaleGeneration`, `QueueFull`); `DurabilityUnknown` after submission (poisoned). |
| `recover(from, record_at) -> Result<u64>` | After a reopen: walks your records from `from` (0, or where an append or a batch started), positions the next append after the last, and returns where it starts. `record_at(offset, bytes) -> Option<usize>` says how long the record there is, or that there is none; it gets at least 64 KiB (fewer only before the region's end or bytes the device cannot read), and is asked again with all of a longer record. A half-written record in the middle of a block is passed over. `Corruption(MediaError)`, the region left unpositioned, where the device cannot read bytes a record may lie in; `NotWritten(MayBeOlder)` while `may_be_older()`; else as `scan` and `resume_at`. What the records must carry, and when one may be acknowledged: [Guide, section 7](./GUIDE.md#7-recovery-read-only-open-scan-resume). |
| `resume_at(offset) -> Result<u64>` | After a reopen, positions the next append at `offset` rounded up to a block; `recover` finds it too. Appends are refused (`NotPositioned`) until called. Never moves backwards. Refused on a read-only store (`NotWritten(ReadOnly)`), which flushes nothing at open, while the region is claimed for combining (`InvalidOptions`), and while `may_be_older()` (`MayBeOlder`). |
| `may_be_older() -> bool` | Whether a newer generation, with acknowledged records, may have been lost to sight: the header's other copy is damaged, unreadable or blank, and nothing shows it was the older one. Then every append, `recover`, `resume_at` and `grow` are refused `NotWritten(MayBeOlder)`, and so are a copy and an export without `accept_older`; what to do: [Guide, section 7](./GUIDE.md#7-recovery-read-only-open-scan-resume). It cannot see a header write that never reached the medium, a first recycle that reads back as zeros, nor damage to the region table's newest copy after a crash (look at `damaged_slots` in the open's report). Also on page regions, where every write and `grow` are refused. |
| `accept_older() -> Result<()>` | Goes on with the generation in use: its header written over the copy in doubt and once more over the other, durably; after an error the region is in doubt as before. Look for the newer generation's records first. Also on page regions. |
| `recycle() -> Result<AppendRegion>` | Starts the next generation with its append position at 0; returns its handle. Where a newer generation may have been lost, and once after `accept_older`, the new one is two on. If the region `may_be_older()`, ask the new handle the same: `Ok` with one that still says so is a recycle half made (the system refused its second header write); it refuses appends (`MayBeOlder`), and calling `recycle` on it again finishes it, or returns why the system still refuses. |
| `release(self) -> Result<()>` | Gives the region's space back. |
| `generation() -> Generation` | The generation this handle writes. |
| `tail() -> Option<u64>`, `durable_through() -> Option<u64>` | Where the next append starts, and the offset before which every byte is durable. `None`: not known, after a reopen until `resume_at`, and always on a read-only open. An empty region whose position is known says `Some(0)`. `None` too through a handle from before a recycle or a release, and while either is under way, one then refused included. |
| `size()`, `capacity()`, `block_size()` | The data area's size as provisioned or grown (not how much was written), how far it grows without new space, the block size. |
| `set_force_data_sync(bool)`, `force_data_sync()` | Every barrier on the region issues a data sync, even on a power-safe store (also on page regions and slots). Runtime only: set it again after each open. |

---

## 3. Page regions

`PageRegion`: blocks you address yourself, overwritten in place.

| Item | Description |
|---|---|
| `name()`, `id()` | The region's name, and the id its positions, receipts and errors carry. |
| `pos(offset) -> Result<RegionPos>` | A checked position: block-aligned and inside the region. |
| `write(RegionPos, &[u8]) -> Result<WriteTicket>` | Writes whole blocks (any number). |
| `sync_through(&WriteTicket) -> Result<DurableReceipt>` | Makes the ticket's write durable, with every other write to the store that completed before the call. |
| `write_durable(RegionPos, &[u8]) -> Result<DurableReceipt>` | `write` then `sync_through`. |
| `write_after(&[DurableReceipt], RegionPos, &[u8]) -> Result<WriteTicket>` | `write` for pages that point at durable bytes; checked as `append_after`. |
| `batch() -> PageBatch` | A batch of page writes. |
| `read(RegionPos, &mut [u8]) -> Result<usize>` | Reads any length at a position. Copies, as an append region's `read` does; `scan` and a `Submitter`'s `read_page` do not. |
| `scan`, `scan_with`, `read_stream`, `read_stream_with`, `stream_range`, `grow`, `recycle`, `release`, `generation`, `block_size`, `size`, `capacity` | As for append regions (a page region's stream reads the whole range, and is no snapshot). |

---

## 4. Batches

### `AppendBatch`

Records packed back to back in the device's own buffers; one reservation, the fewest writes, one barrier.

| Item | Description |
|---|---|
| `append(&[u8]) -> Result<BatchOffset>` | Adds a record (copied once); returns where it lies in the batch. Once the batch is written, `pos.record(at)` on the position `write` or `commit` returned gives its offset in the region (seldom on a block boundary: a read starts at the block that holds it). |
| `append_with(len, impl FnOnce(&mut [u8])) -> Result<BatchOffset>` | Adds a record encoded in place in a zeroed slice, with no copy. At most `max_in_place()` bytes. |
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
| `name()`, `id()` | The slot's name, and the id its receipts and errors carry. |
| `commit(&[u8]) -> Result<DurableReceipt>` | Commits a new version: one block write, one barrier. |
| `read() -> Result<Option<Vec<u8>>>` | The current version, or `None` if none was ever committed. After a crash or damage it may be an older one, or `None` where the first was lost: `may_be_older()`. `Corruption(Metadata)` for a header that does not decode. |
| `may_be_older() -> bool` | Whether a newer version than `read` gives may have been committed and lost: the other copy is damaged or blank, and nothing shows it was the older one; or a commit through this open ended `DurabilityUnknown`. A crash during a commit that gave no receipt looks the same as damage to one that had it, so it does not say that anything was lost: keep a version number of your own in the object and compare it with your records (a receipt's generation is used again after a lost commit). False after the next commit, whichever handle made it: ask before you read. Two losses it cannot see: a commit whose block never reached the medium, the two versions before it still whole; and a slot's very first commit whose block reads back as zeros. |
| `capacity() -> usize` | The largest payload: the block size less 192 bytes of headers (3,904 bytes at 4 KiB; a format-1 slot, less 176), and at most about 64 KiB whatever the block size. |

---

## 6. Directories

`Directory`: small objects as ordinary files, each replaced atomically and durably.

| Item | Description |
|---|---|
| `Directory::open(path) -> Result<Directory>` | Opens an existing directory with the default options, and tries a directory flush. If that fails, `replace` and `remove` are refused before any write (`Unsupported(DirectoryFlush)` or `Io(SyncDir)`); `read` still works. On Windows it gives a file its name that a crash left between the two steps of a replace, holding the change lock for that moment. |
| `Directory::open_with(path, DirectoryOptions)` | As the options say. |
| `DirectoryOptions` | `#[non_exhaustive]`, `Default`, a `with_*` method for each field. `create`: make the directory if it does not exist (default: `NotFound`). `trust`: the trust inputs. `open_budget`: the files `read` keeps open (default 64); 0 is refused `NotWritten(InvalidOptions)` before anything is opened. `max_object`: the largest object the handle writes or reads (default `DirectoryOptions::DEFAULT_MAX_OBJECT`, 16 MiB): a larger `replace` is refused `NotWritten(TooLarge)` before anything is written, a longer file by `read` before anything is allocated. `max_object()` on the handle tells it. |
| `replace(name, &[u8]) -> Result<DirectoryReceipt>` | Temporary file, exact length, flush, rename over the target, directory flush. The file holds the old or the new bytes after any crash. One replace at a time in a directory, across handles and processes (the `.sio-lock` file): another fails `Locked` with nothing written; a file system that cannot lock gives `Io(Lock)`. Names that could resolve to another file are refused (`NotWritten(InvalidName)`, also in `read` and `remove`): longer than 247 bytes, ending in `.` or a space, shaped like a Windows short name, a Windows device name, or the directory's own `.sio-lock`, `*.sio-tmp` or the name a new file has before the rename on Windows (`CURRENT.sio9pvx`) (compared as a case-insensitive file system compares names: case folded, characters a file system may take for ASCII folded to it (`ſ`, `ı`, Kelvin `K`, fullwidth forms U+FF01 to U+FF5E, the one dot leader U+2024, the small full stop U+FE52 and the small hyphen-minus U+FE63), ignorable code points dropped). On Windows, on a local NTFS or ReFS volume, a rename over a name another handle holds (a program that has the file open without sharing deletes; or a remove, the file delete-pending until the remover's handle closes) fails `NotWritten(NameBusy)`: nothing replaced, the temporary file removed, the handle not poisoned; replace again. A read-only file there is `NotWritten(AccessDenied)` in the same way. On Linux and macOS a rename over a name just removed makes it again. |
| `replace_batch(&[(&str, &[u8])]) -> Result<DirectoryReceipt, BatchError>` | Replaces many files with one directory flush: every new file written, set to its exact length and flushed, then every rename in the batch's order, then one directory flush. Each file holds its old or its new bytes after any crash, but the batch is **not atomic across files**: a crash may leave some renamed and some not. `Ok` means every file holds its new bytes durably; an empty batch writes nothing (on a poisoned handle it returns `Poisoned`). The renames are durable only with the final flush, so their order does not survive a crash: write a pointer file with its own `replace` after the batch. Refused before anything is written: a name `replace` refuses, a name given twice (compared folded, as for reserved names, and then with each character's uppercase lowercased, so `ς` and `σ`, and `ß` and `ss` even on a case-sensitive file system, are one name: `NotWritten(InvalidOptions)`; two spellings under Unicode normalization are not detected, and on a file system that takes them for one file that file ends whole with one item's bytes and the handle may poison), an item longer than `max_object()`. Holds the lock and this handle's change mutex for the whole batch, as `replace` does. Open files: one per item until its rename where the platform renames by handle (Windows); where it renames by name (Linux, macOS, `Platform::renames_by_name`) each new file is closed once flushed. `BatchError` (`#[non_exhaustive]`; `error`, `renamed`; converts into `Error`): the error, and how many of the batch's first items were renamed (0 for every failure before the first rename, no target touched); with an error from item `renamed`'s own rename, that one may or may not have been. A rename meeting a name another handle holds, or one it refuses access to (`AccessDenied` in place of `NameBusy`), on a local NTFS or ReFS volume, changed nothing: that item and every later one not renamed, their temporary files removed, the handle not poisoned; the error is `NotWritten(NameBusy)` with `renamed` 0 (no target changed), else `PartlyApplied { done: renamed, cause: NameBusy }`, the `renamed` before it flushed durably (a failed flush of those is `DurabilityUnknown`); converting into `Error` keeps the count. A failed or short write completion, a failed length update or flush of a new file, and any other failure from the first rename on, return `DurabilityUnknown` and poison the handle; every other error (`Locked`, `Io(Open)` of an existing `.sio-lock`, `Io(Write)` from a refused submission, `Io(Create)`, `UnsafeDevice`, `Unverified`, `NoSpace`, `NotWritten(PoolExhausted)`, ...) has `renamed` 0 and no target touched. |
| `read(name) -> Result<Vec<u8>>` | Reads a whole file with direct I/O; `NotWritten(TooLarge)` for one longer than `max_object()`, nothing allocated. Keeps the file open for the next read, at most `open_budget` files, the least recently used closed first. A `replace`, `replace_batch` or `remove` through this handle drops the handle of every name that may be the same file (equal folded, or either name non-ASCII), and a read that opened the old file meanwhile never keeps it; a cached read makes no lookup by name. |
| `forget(name)` | Drops the handle `read` keeps for `name`, and for every name that may be the same file (equal folded, every non-ASCII name, and, for a non-ASCII `name`, every name): for a file changed through another handle or process, which the handle cannot see. A read in flight keeps its own handle. |
| `health() -> HealthReport` | As `store.health()`, for the device under the directory. `NotNeeded` until a `replace` has probed it. |
| `DirectoryReceipt` | `#[non_exhaustive]`: `class` and `label`, the durability class the change is durable at and why it is trusted. `None` until a `replace`, or a `replace_batch` with an object, has probed the device (a `remove`, a `sync` or an empty batch before that). |
| `remove(name) -> Result<DirectoryReceipt>` | Unlinks, then flushes the directory. Takes no lock, except to finish a replace a crash cut short on Windows (`Locked` then while another handle or process changes the directory; `Io` if it cannot be finished). With a replace of the same name racing it through another handle: either order on Linux and macOS; on Windows the replace may instead fail `NotWritten(NameBusy)` (the remove won), and a remove whose file the replace renamed over meanwhile is `Ok` (the remove first; the name holds the new file). Two removes racing: the name gone, each `Ok` or `NotFound`; on Windows and macOS both may be `Ok`, so an `Ok` does not say this call alone removed it. A file another program has open without sharing deletes (Windows, a local NTFS or ReFS volume) stays: `NotWritten(NameBusy)`, the handle not poisoned; so does a read-only one: `NotWritten(AccessDenied)`. |
| `sync() -> Result<DirectoryReceipt>` | Flushes the directory. |
| `class()`, `decision()` | The device's class, once a file has been opened through the handle. |

A failure from the rename on (or of the new bytes' write or flush) returns `DurabilityUnknown` and poisons the handle, except at a name another handle holds on a local NTFS or ReFS volume, or one it refuses access to there (`AccessDenied` in place of `NameBusy`), where nothing changed: `NotWritten(NameBusy)` from `replace`, from `remove` and from a batch that renamed nothing, `PartlyApplied { done, cause: NameBusy }` from a batch that renamed `done` first (those durable), the handle usable either way.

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

A caller's `scan` is a background call (I/O class `Background`): it reads in `background_io` pieces, each admitted against the device's pacing while its commits are active, which limits its effect on them. `scan_with(from, ScanOptions::default().with_class(IoClass::Read), visit)` reads as a foreground read instead: whole chunks (`max_io`), unpaced, for a scan its caller waits on (a recovery at open, say). It competes with commits unpaced, so their latency may rise while it runs (G19 bounds background work only). Either class holds its buffers under the pool's background cap, so half of each buffer class stays for commits. Any other class is refused `NotWritten(InvalidOptions)` before any I/O.

---

## 9. Space

| Item | Description |
|---|---|
| `store.reserve_for(tag, bytes) -> Result<Reservation>` | Checks the tag's cap and grows the container so provisioning from the reservation cannot run out of space. `NoSpace` when it does not fit; never poisons. |
| `reservation.provision_append_region(name, bytes)`, `provision_page_region`, `provision_slot` | Provisions from the reservation. |
| `reservation.tag()`, `remaining()` | The tag; bytes still reserved. The rest returns when dropped. |
| `store.set_cap(tag, Option<u64>)` | A tag's hard cap on its regions plus reservations (in memory). |
| `store.extent_of(bytes) -> Option<u64>` | A region's footprint: data rounded to a block, plus two header blocks. |
| `store.space() -> SpaceReport` | `container`, `regions`, `released`, `reserved`, and `tags: Vec<TagSpace>` (`tag`, `logical`, `physical`, `reserved`, `cap`). |

---

## 10. Device evidence and trust

| Item | Description |
|---|---|
| `probe(dir) -> Result<Probe>` | The `Evidence` and `ClassDecision` for the device under an existing directory (creates and removes a small temporary file; `NoSpace` where there is no room for it). |
| `copy_store(from, to, CopyOptions) -> Result<CopyReport>` | Copies a store (format 1 or 2) into a new format-2 store in `to`: the source opened read-only, every region recreated with its attributes and data, built under `COPYING`, closed cleanly (a failed close fails the copy), its source stamp `store.sio.source` written durably beside it (what a swap compares: [FORMAT Part IV](FORMAT.md#part-iv-the-source-stamp-storesiosource)), and renamed into place only when whole and durable (`to`'s `COPY_LOCK` held throughout). A stamp left with no temporary store is a swap not finished: `NotWritten(SwapPending)`. `CopyOptions::store` holds the target's `StoreOptions` (trust among them). `CopyOptions::accept_stale_pages` copies a source with a stale or lost table page or unusable entries instead of refusing it: a stale page's regions in full. `CopyOptions::accept_older` copies a log or page region that `may_be_older()` as it is (without it, `NotWritten(MayBeOlder)`). `CopyOptions::share` shares the source's blocks where it can: [section 19](#19-copies-that-share-blocks). `CopyReport` has `regions`, `bytes`, `shared_bytes` (those of `bytes` shared instead of written), `source_format`, `maybe_older` (the slots, logs and page regions, by name, that may be older than their last version: the copy's logs and page regions say so as the source's do, its slots do not), and, for such a copy, `omitted`, `lost_pages`, `stale_pages`, `verified_up_to` and `superseded` (what the copy cannot vouch for: [GUIDE §15](GUIDE.md#15-a-damaged-region-table-the-three-ways-out)). After `AlreadyExists` or `DurabilityUnknown` the store is not proved to be there: keep the source and use another, empty directory ([Guide, section 14](./GUIDE.md#14-stores-made-before-05)). |
| `verify_copy(from, to, VerifyOptions) -> Result<CopyCheck>` | Whether the store in `to` is a complete copy of the store in `from`, the two paths as `copy_store` took them: both opened read-only (writers locked out, `Locked` if one holds either) and compared, every region's name, kind, generation, size, tag, cap and fill, and every byte, slots' objects and shadow regions' roots and pages included, every shadow page in use held to its checksum; then the copy's directory synced, so its name is durable. No byte of either store changes: the copy can still be swapped in. `CopyCheck::is_complete()` is the answer; `problems` (`CopyProblem`, the first 256; `more_problems` counts the rest) says why not; `limits` (`CheckLimit`) says what could not be shown, whatever the answer, so read it before acting on a yes; `regions` and `bytes` count what was compared. Each data byte is read once from each store, as background I/O (a shadow region's tree pages once more, and one that differs again page by page, unpaced). An `Err` is never "not a copy": the check did not finish. `NotWritten(InvalidOptions)` for one store given twice, `NotWritten(WrongWayRound)` for a copy given first and the store it was made from second (its stamp says so), `NotWritten(SourceChanged)` if either was renamed away meanwhile, `NotWritten(PoolExhausted)` without memory for a shadow region's page map, `DurabilityUnknown` if the copy's directory could not be synced (that copy is `Unproved` from then on, as one whose check was killed during that sync), `UnsafeDevice` or `Unverified` (reason `BackupFailed`) if nothing differs but the copy's drive reports that its power-loss backup has failed and its flushes may do nothing (`VerifyOptions::store`'s `trust` allows it, as an open's does), `Io` also where that directory cannot be written. What a yes does not cover: [Guide, section 14](./GUIDE.md#14-stores-made-before-05). |
| `CopyProblem`, `CopySide`, `CopyDoubt`, `CopyAttribute`, `CheckLimit` | What a `CopyCheck` lists: why the copy is not complete, in which of the two stores, why that store is not whole by its own report, which attribute of a region differs, and what could not be shown. Each prints as a sentence. |
| `COPY_UNPROVED` | The mark (`store.sio.unproved`) beside a store whose name was never proved durable ([Format, Part IV](./FORMAT.md#part-iv-the-source-stamp-storesiosource)). |
| `SWAPPING` | The file (`store.sio.swapping`) that says, where no store is beside it, that a crash cut a swap into this place short, and of which copy: it holds that copy's stamp. |
| `swap_into(copy, store, SwapOptions) -> Result<SwapReport>` | Puts the copy in `copy` (made by `copy_store` from the store in `store`) in that store's place, in one rename, only if neither store changed since the copy (its stamp compared: [FORMAT Part IV](FORMAT.md#part-iv-the-source-stamp-storesiosource)), else `NotWritten(SourceChanged)` with nothing moved. The source's directory synced first, then the copy's, then the stamp removed; run again after a crash, it finishes (`SwapReport::resumed`). Between the steps of a rename that a crash cut short (Windows; `open` answers `SwapUnfinished`), the copy of that swap is taken even if it was written to since, and any other is `NotWritten(SwapUnfinished)`. `Locked` while a writer holds the source, anyone holds the copy, or another swap (`SWAP_LOCK`, `store.sio.swap-lock` in the source's directory) or copy (`COPY_LOCK`) runs there; readers of the source keep the old store. `NotWritten(NoStamp)` without a stamp, `NotWritten(LossyCopy)` for losses not accepted (`SwapOptions::accept_losses`; `SwapReport::losses` counts them), `Unsupported(Platform)` across file systems, `NotWritten(NameBusy)` while another program has the source or the copy open without sharing deletes (Windows; nothing moved, run it again; on a volume that is not local NTFS or ReFS it can be `DurabilityUnknown`), `NotWritten(AccessDenied)` over a read-only source (Windows, a local NTFS or ReFS volume; nothing moved: allow the access, then run it again). `UnsafeDevice` or `Unverified` (reason `BackupFailed`) on a drive that reports that its power-loss backup has failed and whose flushes may do nothing: asked once, before the first change, not where a cut swap is finished; `SwapOptions::trust` (`with_trust`) allows it, as an open's does. `NotWritten(SyncedFolder)` in a folder that a cloud program syncs, only where that `trust` says `SyncedFolders::Refuse`. `SwapOptions::expect` takes the copy's report: with it, any other copy found there is `NotWritten(SourceChanged)`. The swapped store has the copy's volume id. `CopyReport::losses()` gives a report's counts as the stamp records them (`CopyLosses`). |
| `DurabilityClass` | `PowerSafe`, `FlushRequired`, `Unverified`, `Unsafe`, from the strongest. `at_least(floor)`: whether it promises at least what `floor` does; `allows_durable()`, `needs_flush()`. |
| `ReceiptLabel` | `Evidence`, `Certified(id)`, `Attested(id)`, `Overridden(reasons)`. `is_backed()`: whether the device's evidence or a certificate on store-io's own list stands behind it (the first two). The list is empty today, and no caller can set `Certified` ([Durability](./DURABILITY.md), section 6). |
| `ClassDecision` | `class`, `label`, `durable_open: DurableOpen` (`Allowed`, `Overridden`, `RefusedUnsafe`, `RefusedUnverified`; `proceeds()` for the first two), `reasons: ReasonSet`, `missing: MissingSet`, `power_safe_candidate`. |
| `Trust` | `attestation: Option<CertId>`, `override_refusal: bool`, `synced_folders: SyncedFolders` (in a folder that a cloud program syncs: `NoNewStore`, the default, opens what is there and makes nothing new, `Refuse` opens nothing for writing and swaps nothing in either, `Allow` makes new stores too); `#[non_exhaustive]`, a `with_*` method for each. |
| `Reason`, `Missing` | One reason a device is refused or capped, and one piece of missing evidence: the members of `ReasonSet` and `MissingSet` ([Durability](./DURABILITY.md), sections 4 and 5). |
| `RegionId`, `Generation`, `VolumeId` | A region's id in the region table, a region's generation, and the store's identity. |
| `CONTAINER` | The container's file name inside the store directory (`store.sio`). |
| `Evidence` | Device facts (model, firmware, bus, write cache, FUA, power protection, block sizes, atomic-write fields), file-system facts (kind, mount options, direct-I/O alignment, flush support), the storage stack, hypervisor, privilege, kernel, and what was missing. Its parts' types are in `store_io::evidence`. |

All four take where from, then where to: `copy_store(old, new)` and `verify_copy(old, new)` go from the store to its copy, and `swap_into(copy, store)` goes the other way, the copy into the store's place. Two paths given the wrong way round are refused where the copy carries the stamp that names the store it was made from: `verify_copy` says `WrongWayRound`, `swap_into` finds no stamp (`NoStamp`). An import, and a copy made before 0.6.3, has none: `verify_copy` then compares the two as given and reports `NoStamp` among its limits, so mind the order yourself.

---

## 11. Errors

`Error` (with `Result<T>`) is one enum with a plain-English `Display`:

| Variant | Meaning |
|---|---|
| `NotWritten { cause: NotWrittenCause, ctx }` | Refused before any target changed: before reaching the device, or after writing only the library's own scratch files (a `Directory` change's temporary files: a replace at a busy or a refused name, a fill out of buffers or queue room after earlier chunks), removed again; a retry once the cause is fixed is safe. From a `Directory` change, the display's "media untouched" means its targets. The causes are listed below. |
| `DurabilityUnknown { op, raw, ctx }` | Failed after submission; the domain is now poisoned. |
| `PartlyApplied { done, cause }` | A batch stopped partway with every target's state known: its first `done` changes made and durable, the next refused for `cause` before changing anything, no later one tried; this call poisoned nothing. Today only `Directory::replace_batch` at a name that is busy (`NameBusy`, Windows) or that Windows refuses access to (`AccessDenied`), after `done` renames. Not `NotWritten`, since targets changed: retry the items from `done` on. |
| `Poisoned { first }` | An earlier failure poisoned the domain. |
| `NoSpace { tag, ctx }` | The file system, a quota, a tag's cap or a limit of the format (`tag` says which) has no room: from a reservation, creating a store, provisioning, growth, `unshare`, a copy, its check or its swap, an export, an import, `probe` or a `Directory` change. Nothing poisoned. (A copy, an import or an export into a store that did not fit removes its temporary store, `store.sio.copying`.) A write into a ready region is never short of space, except where its blocks are shared ([section 19](#19-copies-that-share-blocks)): that failure comes after submission and poisons (`DurabilityUnknown`). |
| `Corruption { kind, ctx }` | `MediaError`, `HeaderCrc`, `IdentityMismatch` (deprecated: nothing returns it), `Metadata`, `Fork`, `Truncated` (the container is shorter than its metadata says). |
| `UnsafeDevice { reasons }`, `Unverified { missing, reasons }` | The device was refused. |
| `Unsupported { what }` | A capability the platform lacks; or (`FormatVersion`) a store or an export of a newer format, or a format-1 store opened for writing (copy it with `copy_store`). |
| `Locked` | Another holder has the lock (another handle, in this or another process, holds the store, or another handle or process is replacing in a directory). |
| `NotFound { what }`, `AlreadyExists { what }` | A store, a region or slot, or a file of a `Directory` or an export. A region lookup is by name and kind: `NotFound` means that no region of that kind has the name, and the name may still be taken by one of another kind (provisioning then says `AlreadyExists`). From a copy or an import, `AlreadyExists` means a file named `store.sio` is in the target (or, on Windows, still being deleted there), never that it is a copy of the source. |
| `Io { op, raw, ctx }` | A setup or metadata failure; durable data unaffected. |

| `NotWrittenCause` | Meaning |
|---|---|
| `Misaligned` | An offset or length is not a multiple of the block. |
| `OutOfBounds` | The range passes the end of the region. |
| `ForeignPosition` | The position or ticket belongs to another region, store or open. |
| `StaleGeneration` | It belongs to an earlier generation of the region. |
| `OverwritesDurable` | Deprecated: nothing returns it. Gone in 1.0. |
| `PoolExhausted` | No buffer of the size is free. Retry when operations complete, or raise the pool. |
| `TooManyInFlight` | Too many writes are in flight on the region. Retry. |
| `NotReady` | The region is released, shared, or failed its check; or (`accept_page_rollback`) the page is lost. |
| `RegionFull` | The append, or the transaction's pages, do not fit in the region. |
| `Empty` | There is no data. |
| `TooLarge` | The data passes the slot's, buffer's or root's capacity. |
| `InvalidName` | The name is empty, too long, holds NUL, or (`Directory`) could name another file. |
| `ReadOnly` | The store or the region is open read-only. |
| `QueueFull` | The queue is full, or a `Submitter` holds as many operations as its depth allows. Collect completions and retry. |
| `Interrupted` | Stopped before any I/O was issued, or a read's bytes never came back. |
| `NotPositioned` | The append region was reopened: call `recover` or `resume_at` first. |
| `Overlap` | Two writes of one batch overlap, a second transaction on a shadow region, or something still holds what the call would change. |
| `ForeignBuffer` | The buffer is not of this store's pool. |
| `Frozen` | A table page is stale or lost: nothing may be provisioned, grown or released. |
| `InvalidOptions` | The options contradict each other or the call, or one is not allowed: where that is a number, `ctx.option()` names it. |
| `NotPrefix` | A dependent write names an append region's receipt that is not a durable prefix. |
| `SameDevice` | Copies meant for distinct devices are not known to be on distinct ones. |
| `Paced` | Background work held back while commits are active, returned with its buffer. Reap and retry. |
| `SwapUnfinished` | `open` or `create` where a crash cut a `swap_into` short on Windows: no store is here, and the new one is whole in the copy's directory. Run the swap again with the same copy; `swap_into` answers this for any other. Until then the copy is the only store: do not remove it. `swap_into` answers it too where another store was made in the place since (by 0.8): move that one's `store.sio` away first. (`store.sio.swapping`, `SWAPPING`, lies here; without that file, this place is free and the copy stays where it is.) |
| `WrongWayRound` | `verify_copy` was given a copy first and the store it was made from second. Turn the two round. |
| `SyncedFolder` | A cloud program syncs the folder, and `Trust::synced_folders` allows no store there (by default no new one). Choose another folder. |
| `SwapPending` | The directory holds a copy's stamp and no store: finish the swap. |
| `SourceChanged` | The source, the copy or the reported state is no longer what the caller was told of. Before you remove a copy for it, make sure that the store in place is the one with your data. |
| `MayBeOlder` | An append, `recover`, `resume_at`, `grow` or a page write of a region that `may_be_older()`, or a copy or an export of its store without `accept_older`. |
| `NoStamp` | The directory holds no copy made by `copy_store`, or its swap is finished. |
| `LossyCopy` | The copy could not carry everything: accept its losses to swap it in. |
| `RollbackPending` | The shadow region reports a rollback: accept it first. |
| `NameBusy` | Windows, a local NTFS or ReFS volume: another handle or program holds the name a `replace`, `remove` or `swap_into` was to change: it is open without sharing deletes (some backup and scanning tools), or, for a `replace`, being deleted (a `remove` or a `swap_into` finds such a name gone: `NotFound`). Nothing changed; call again. On any other file system it is `DurabilityUnknown`, for one that replaces in steps may have changed something first; there only a file `swap_into` cannot open, held so, is `NameBusy`. A refused `replace` then leaves the new bytes under the name a new file has before the rename (`CURRENT.sio9pvx`), or in `<name>.sio-tmp` where nothing had the name, until the next change of that name. ReFS of Windows Server 2025 answers as NTFS does; on ReFS of Windows Server 2022 a `replace` of a file held so is `AccessDenied` instead (both seen on GitHub's runners). |
| `AccessDenied` | Windows, a local NTFS or ReFS volume: a `replace`, `remove` or `swap_into` was refused access to the name: a read-only file, or a directory under that name. Nothing changed; calling again does not help until the access is allowed. On ReFS of Windows Server 2022 a `replace` over a file that is merely open is refused so too, for renames there have no POSIX semantics: calling again helps once it is closed (seen on GitHub's runner; ReFS of Windows Server 2025 replaces an open file). On any other file system such a refusal is `DurabilityUnknown`: a network file system may give it after it changed something. |
| `NotOffered` | Windows, a local volume: its file system says that it does not offer the change of a name (the rename of a `replace`, a `remove`). Nothing changed, the handle works on, and calling again does not help. On a network volume the same answer is `DurabilityUnknown`. |

`ErrorContext` names the region and byte range (`ByteRange`) where known, and `reason()` says `BackupFailed` where a change is in doubt because the drive reported its power-loss backup failed. `option()` gives a `RefusedOption` where the number of one option alone was refused: its `name`, the number `given`, the smallest and largest `allowed`, and a `note` in words (the error's text says all of it). It is `None` where two options do not go together, or where what is wrong is not a number; the text says what it is. `OsError` keeps the raw errno, Win32 or NTSTATUS code (`OsErrorSource`: `Errno`, `Win32`, `NtStatus`, `Sim`).

```rust,ignore
if let Err(Error::NotWritten { ctx, .. }) = Store::open_with(path, options) {
    if let Some(o) = ctx.option() {
        // background_io is 6000, allowed: 4096 to 262144, a multiple of 4096
        log(o.name, o.given, o.allowed);
    }
}
```

The variants' payloads: `NotWrittenCause` (above); `CorruptionKind` (the `Corruption` kinds above); `Capability` (what `Unsupported` names: `FormatVersion`, `DirectoryFlush`, `Unshare`, `Platform`, `Clone`; and two that nothing returns, deprecated: `TrimInPlace`, `AtomicWrite`); `Op` (the operation that failed, in `DurabilityUnknown` and `Io`: `Write`, `Read`, `FlushData`, `FlushAll`, `SyncDir`, `Rename`, `Create`, `Open`, `Allocate`, `Release`, `Lock`, `Probe`, `Unlink`, `Queue`, `Clone`); `Named` (`Store`, `Region`, `Slot`, `File`: what `NotFound` and `AlreadyExists` name); `ReserveTag` (what ran out, in `NoSpace`: `Caller`, `Table`, `RegionLimit`, `Extents`, `Growth`); `FirstCause` (what `Poisoned` carries).

---

## 12. The engine and platforms

- With the feature `engine` (off by default, and outside the promise of section 20): `store_io::engine` is the generic engine (`engine::Store<P>` and friends) over any `Platform`, including the deterministic simulator used by store-io's own tests; `NativePlatform` names the backend; `store.engine()`, `Store::from` and `engine::Store::from` go between a `Store` and the engine's.
- The native backend is `store_io_win::WinPlatform` on Windows and `store_io_posix::PosixPlatform` on Linux and macOS. On macOS the store's class needs an internal device (DiskArbitration and IOKit; `DeviceNotInternal` otherwise), every flush is `F_FULLFSYNC`, and nothing is power-safe ([Platforms](./PLATFORMS.md), section 5). On other targets only the shared types compile.
- The submitter: `Store::submitter(SubmitterConfig)` returns a `Submitter`, which keeps many operations in flight from one thread with owned buffers and completion tags ([GUIDE section 13](GUIDE.md#13-many-operations-from-one-thread-the-submitter)). Its types are in `store_io::submit`:
  - `SubmitterConfig` (`depth`: operations in flight, 64 by default, 1 to `MAX_DEPTH`: one outside is used as the nearest inside, which `Submitter::depth()` tells, and refused from 1.0 on; `class`: [section 16](#16-background-io-and-pacing)), `MAX_DEPTH`;
  - `WriteMode` (`Plain`, `Durable`);
  - `Completion` (tag, buffer, outcome), `Completions`, `Done` (`Written`, `Read`, `Synced`, `Flushed`), `Written` (ticket and receipt), `Rejected` (error and buffer; end a pattern on it with `..`);
  - `IoBuf`, `Waker` (`wake()`).
- Methods:
  - Submission: `take_buf`, `max_buf`, `append`, `write`, `append_after`, `write_after` (dependent writes, checked as the blocking ones; refused with the buffer), `read_append`, `read_page`.
  - Barriers: `barrier(&ticket, tag)`, `barrier_all(tag)`.
  - Completions: `reap`, `wait(min)`, `in_flight`, `waker`.
- NUMA (PLANNING R5.11): `Platform::set_thread_node(node) -> Option<RawResult<()>>` (provided, default `None`) restricts the calling thread to a node's CPUs (Linux and Windows backends; the simulator records the calls, `World::set_thread_node_result` and `World::thread_node_calls`); `store_io_buf::BufPool::with_placement(&PoolConfig, &Placement)` (`Placement::on_node`, `with_registrar`, `#[non_exhaustive]`) places a pool's arena and registers it, `BufPool::binding() -> NodeBinding` (`NotAsked`, `Placed(node)`, `Unsupported`, `Failed { node, code }`) says how; `Arena::placed(len, node)` and `Arena::binding` at the arena level.
- Platform methods added in 0.6, for an outside implementer of `Platform` (the rustdoc says which have defaults): clocks for pacing (`clock`, `monotonic_ns`, `coarse_clock`); device and file identity for `StoreSet` and swaps (`device_identity`, `identity_scope`, `file_identity`, `path_identity`); `free_space` and `dir_is_empty` for import and `FileSink`; shared blocks (`clone_block`, `clone_range`, `unshare_range`, and `RangeState::shared_bytes`); renames (`rename_across` for swaps, `renames_by_name` and `rename_replace_closed` for directory batches); `set_thread_node` (above); `performs_inline`, and `perform_write` and `perform_flush` (each on `Platform` and on `Queue`), for writes and flushes made without a queue, and `Queue::submit_digested` for CRCs taken as bytes are written. `store_io_core::errno::is_cross_device`, `is_clone_unsupported` and `is_clone_refused` classify the raw errors.
- `LinuxTier`, `IoPath` and `IoInterface` (`IoUring`, `Synchronous`, `Iocp`, `Simulator`, `Other`) describe the kernel interface a store uses; `IoPath::fallbacks` counts the operations of the process that io_uring finished with a blocking call (0 on every other interface; `store_io::io_uring_fallbacks()`, on Linux alone, is deprecated).

---

## 13. The `store-io` tool

Built with the `cli` feature (`cargo install store-io --features cli`):

```text
store-io probe [--json [--names]] <dir>
                        evidence and durability class of <dir>'s device
store-io info [--json [--names]] <store>
                        a store's report, regions and space (read-only)
                        (--json: the report as JSON, section 21; --names: with
                        serial numbers and other names)
store-io copy [--override-refusal] [--accept-stale-pages] [--accept-older] <old> <new>
                        copy the store in <old> into a new format-2 store in <new>
                        (--accept-stale-pages: a damaged table copied as far as it
                        can be; --accept-older: a log or page region that may be
                        an older generation copied as it is, in doubt; any copy: exit status 3, the copy made, when it lists
                        what it could not vouch for)
store-io verify <old> <new>
                        compare the copy in <new> with the store in <old> it was
                        made from, the order `copy` has, changing neither
                        (exit status 3 when it is not complete; what it
                        could not show is listed also with 0)
store-io swap [--accept-losses] <copy> <store>
                        put the copy in <copy> in <store>'s place, if neither changed
                        since the copy (run again to finish one a crash stopped)
store-io --version      the version (also -V)
```

Exit status: 0 done, 1 failed (the error on standard error), 2 the command line was not understood (the usage printed), 3 a copy that lists what it left out or could not verify, or a check that found the copy not complete.

---

## 14. Stores on several devices

`StoreSet`: stores (one per device, opened as usual) made durable together, one flush per store, the flushes in parallel. No format change and no lock across stores: each keeps its own flush thread, poison and receipts. See [GUIDE section 17](GUIDE.md#17-durable-together-across-devices-storeset).

| Item | Description |
|---|---|
| `StoreSet::new(stores) -> Result<StoreSet>` | Writable stores (the caller keeps its handles; stores on one device are allowed, and flushed separately). Refused: the same open store twice, or two stores with one volume id (a container copied by another tool), `NotWritten(Overlap)`; a read-only store `NotWritten(ReadOnly)`; more than `MAX_SET_STORES` (65,536) `NotWritten(InvalidOptions)`. |
| `len()`, `is_empty()`, `iter()`, `set[i]` | The stores, in set order. |
| `barrier(&[&WriteTicket]) -> Result<Vec<DurableReceipt>>` | Every ticket made durable, each store flushed at most once (none for a power-safe store unless a region forces data sync, or where a finished flush already covers it), every store flushed even if one fails; the first failing ticket's error. |
| `Each<T>` | One result for each thing asked for, in the order asked. `succeeded()` counts the good ones, `all()` gives every value or the first error, `into_vec()` the vector; `each[i]`, `iter()` (`EachIter`) and a `for` loop (`EachIntoIter`) as on a vector; `total()` is how many were asked for, the failed ones too: not a quorum. |
| `barrier_each(&[&WriteTicket]) -> Result<Each<DurableReceipt>>` | One result per ticket, for a quorum: a store's failure is its own. The outer error only for a ticket of no store in the set (`NotWritten(ForeignPosition)`, nothing flushed); per ticket `NotReady` (released), `StaleGeneration` (recycled), `Poisoned`, `DurabilityUnknown` (a store whose flush failed on its flush thread may answer `Poisoned`, the failed flush as its first cause). |
| `distinct(i, j) -> Option<bool>` | Whether stores `i` and `j` share no physical device, read afresh (`Some(false)` when either identity is incomplete; `None` when the set has no such store). |
| `ditto(&[&AppendRegion], bytes) -> Result<Each<WriteTicket>>` | One copy of `bytes` appended to each region (API-10), each on its own device: one result per copy, in the order named; the copies written one after another in set order, one lane at a time; a copy's failure is its store's. Make them durable with `barrier`. Refused before any write: a region of no store in the set `NotWritten(ForeignPosition)`; any pair of the regions' stores not known to be on distinct devices (one store twice, an incomplete identity) `NotWritten(SameDevice)`. |
| `ditto_pages(&[(&PageRegion, RegionPos)], bytes)` | `ditto` for pages, each copy at its position. |
| `append_after(&AppendRegion, &deps, bytes)`, `write_after(&PageRegion, &deps, pos, bytes)` | Dependent writes with dependencies on any store of the set checked as the region's own store's are; a region of a store outside the set `NotWritten(ForeignPosition)`. |
| `stats() -> SetStats` | `barriers`; `stores` (stores waited on: each with a ticket that became ready, flushed or not); `sleeps` (waits for a flush thread's answer); `fallbacks` (stores flushed on the calling thread because no flush thread took them). |

Through a `Submitter`: `set.submit_append_after(&mut submitter, &region, &deps, buf, mode, tag)` and `set.submit_write_after(&mut submitter, &region, &deps, pos, buf, mode, tag)`, refused with the buffer unless the submitter's store is in the set.

---

## 15. Shadow regions

A shadow region holds logical pages changed only by transactions: each commit writes its pages and tree pages to free physical pages, then a new root to the header slot not holding the root in use, so a crash leaves the old version or the new one, never a mix. Format 2 only. On-disk rules: [FORMAT section 22](FORMAT.md). How to use them: [GUIDE section 18](GUIDE.md#18-shadow-paging-transactions-on-pages).

### On `Store`

| Item | Description |
|---|---|
| `store.provision_shadow_region(name, pages) -> Result<ShadowRegion>` | Creates a shadow region of `pages` logical pages of the block size, with the default reserve. |
| `store.provision_shadow_region_with(name, ShadowOptions) -> Result<ShadowRegion>` | As above, as the options say. The whole extent is written with the store's fill pattern, made durable and verified; then both header slots get the first root (version 1, every page unwritten); then the table entry commits. A crash before that commit leaves no region. `NotWritten(InvalidOptions)` or `NotWritten(TooLarge)` for options the format refuses, `AlreadyExists` for a name any region holds (an unavailable one included), `Unsupported(FormatVersion)` in format 1. |
| `store.shadow_region(name) -> Result<ShadowRegion>` | Looks up a ready shadow region. `NotFound` for no such name (a page, append or slot region of that name included); `Corruption` naming the region when the table names it but the open could not use it. |

### `ShadowOptions`

| Item | Description |
|---|---|
| `ShadowOptions::new(pages)` | `pages` logical pages (at least 1) of the store's block size, default reserve. |
| `.with_pages(n)`, `.with_page_size(bytes)`, `.with_reserve(n)` | Builder methods. `page_size`: a power of two from the block size up to the store's largest single write (`max_io`) and at most 16 MiB, so a page is one device write. `reserve`: spare physical pages beyond the logical and tree pages; default twice `pages`, which lets one commit rewrite every page. Fewer is allowed down to the format's least, which always leaves room for a one-page commit. |
| `.pages()`, `.page_size()`, `.reserve()` | What was asked for. |

The physical pages are `N = max(pages + reserve + 3(M + D), 2(pages + M + D) + 3)`, where M and D are the map and directory pages: about three times `pages` by default.

### `ShadowRegion`

| Item | Description |
|---|---|
| `name()`, `id()`, `generation()`, `pages()`, `page_size()`, `physical()` | The region's name, id, generation, logical pages, page size in bytes and physical pages. |
| `version() -> u64` | The version of the root in use: the last commit, or the root a rollback serves. |
| `rollback() -> Option<ShadowRollback>` | The rollback the open reported that no accept has cleared. While there is one, commits are refused (`RollbackPending`) and reads serve the root in use. |
| `is_read_only() -> bool` | The region refuses writes for a reason of its own: its table page is not confirmed, it is possibly superseded, or a header slot shows a `ro_compat_flags` bit this version does not know. |
| `oldest_snapshot() -> Option<u64>` | The oldest version a live snapshot holds: the pages it reaches are not reused while it lives. |
| `free_pages() -> u32` | Physical pages free now. |
| `snapshot() -> Result<ShadowSnapshot>` | Holds the version in use for reading. Allowed while a rollback is reported and on a read-only region or store. |
| `begin() -> Result<ShadowTransaction>` | Begins a transaction on the version in use. One transaction per region at a time (`NotWritten(Overlap)` for a second); `RollbackPending` while a rollback is reported; `ReadOnly` on a read-only store or region. |
| `accept_rollback() -> Result<u64>` | Gives up what the reported rollback lost and returns the stamp, the version now in use (at least two above the root served, and above the number the loss names). The region is read and judged again first: `NotWritten(SourceChanged)` if it no longer judges as reported. Then two durable header writes. `NotWritten(InvalidOptions)` when no rollback is reported. Records `Repair::ShadowRollbackAccepted`. If the second write is refused before it reaches the device, the first alone is the accept (its slot is the root used) and the call returns `Ok`. |
| `release(self) -> Result<()>` | Releases the region: its table entry removed, then its header marked released (the root kept); its space becomes free. `NotWritten(Overlap)` while a transaction or snapshot of it lives. Allowed while a rollback is reported (the rollback goes with the region). |

### `ShadowTransaction`

| Item | Description |
|---|---|
| `base_version() -> u64` | The version it began on. |
| `write(page, &[u8]) -> Result<()>` | Writes one whole logical page, copy-on-write into a free physical page. Room for the commit is taken with each write (the data page, and the page's map and directory pages the first time they are touched): `NotWritten(RegionFull)` when the region has too few free pages, with nothing taken and the transaction still usable. |
| `read(page, &mut [u8]) -> Result<()>` | Reads a page as the transaction sees it: its own write if it made one, else the base version's page. |
| `commit(self, root) -> Result<ShadowCommit>` | Commits with the caller's root bytes and no log position. `NotWritten(TooLarge)` for more root bytes than a root holds. |
| `commit_at(self, root, log_position) -> Result<ShadowCommit>` | Commits with the caller's root bytes and log position (after a rollback, a snapshot of the served version gives its position: replay your log from there). Durable when it returns: every page written, then flushed, then the new root written durably. A failure before the root's write reaches the device leaves the region as it was (a data write or flush that failed on the device poisons the store all the same, as any does: `DurabilityUnknown`); after it, `DurabilityUnknown` (the store is poisoned; the next open finds the base version or the new one). |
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
| `Repair::ShadowRollbackAccepted { rollback }` | What `accept_rollback` did, in `store.repairs()`. |

### Limits

`copy_store` copies a shadow region from its root in use (the copied tree is checked before the target's region exists), its slots fresh (compatibility flags 0: a feature this release does not know is not carried, and the copy is writable), and refuses one with a rollback reported, with or without `accept_stale_pages`: accept it first. It never shares a shadow region's blocks: with `ShareBlocks::Require` it is refused before the target is created (`NotWritten(NotReady)`, naming the region, before the clone checks: also where `Unsupported { what: Clone }` would follow), otherwise the region is copied by bytes. Export never carries a shadow region: `export` (every region) refuses a store holding one, and `export_with` refuses a selection naming one (`NotWritten(NotReady)`, naming the region); a selection without one exports as usual.

---

## 16. Background I/O and pacing

Every I/O has a class (`IoClass`, PLANNING R5.4), which decides what a device's pacing does with it. Pacing changes when background work reaches the device, never what is written or when it is durable. Stores on one device pace together as one device group: a commit on any of them slows background work on all of them. G19 gates a commit's p99 with one background writer at most 2x its idle p99 (CI).

| Item | Description |
|---|---|
| `IoClass` | `#[non_exhaustive]`. `Commit` (the default): every blocking write, batch and slot commit, and a `Submitter`'s writes unless configured otherwise; never paced, its flushes mark the device's commits active. `Read`: a blocking read; never paced, never activity. `Background`: scans, read streams, export, import, `copy_store`, unshare, and `Submitter`s configured so; split into pieces (of `background_io`; a copy's fill and an unshare take pieces of up to 1 MiB while commits are quiet), paced while the device's commits are active. `is_background()`, `is_commit()`, `Display`. |
| `StoreOptions` fields | `background_io`, `background_unpaced`, `background_pacing`, `commit_quiet`, `background_autotune`, `background_depth_max`: see [`StoreOptions`](#storeoptions). |
| `store.qos() -> QosReport` | The store's device pacing now: `paced` (pacing on for the group), `autotune` (on for the group: every member asked, and pacing is on), `depth_max` (auto-tuning's ceiling), `active` (a commit within `commit_quiet`, or a live `CommitHold`), `budget` (background pieces the group admits beyond each background call's own one while commits are active: the floor, 1, unless auto-tuning moves it), `tuned_budget`, `floor_p99_ns` and `loaded_p99_ns` (auto-tuning's latest windows; 0 with it off), `in_flight` (background pieces in flight in the group), `members` (stores in the group), `unknown` (the device could not be named: the store is paced by every commit of its process instead), `background_io` (the piece the store splits at). |
| `store.commit_hold() -> CommitHold` | Keeps the device group's commits active until the hold drops, so background work on the device (of this store or another on it) stays paced at one piece in flight per call. For a layer that commits rarely but needs every commit fast: hold one while transactions are open, drop it when idle. While a hold lives, background work runs at the paced rate. |
| `SubmitterConfig::class` (`with_class(IoClass)`) | `Commit` (default): never paced; its barriers, and on a power-safe store its writes, mark commits active. `Background`: reads and writes go out in pieces of at most `background_io`, admitted by the device's pacing; an operation refused before anything is reserved is `NotWritten(Paced)` with its buffer (reap and retry); its later pieces wait in the submitter and go out at its next `reap` or `wait`, or at its drop; its buffers never hold more than half of a pool class; its barriers and writes never mark commits active. An append whose pieces wait holds back its region's completed prefix, so a commit syncing that region waits for the submitter's thread: keep commits and background appends in separate regions. `Read`: its reads are of the read class, its writes `Commit`. |
| `ScanOptions::with_class`, `StreamOptions::with_class` | `Background` (the default) or `Read`: see [Scans](#8-scans) and [Read streams](#17-read-streams-and-prefetch). |

---

## 17. Read streams and prefetch

A read stream hands a region's bytes back in order as owned chunks, with several reads in flight, for a caller that processes bytes as they arrive (a checksum, a shipment). An append region streams only once positioned (on the writer's handle, or after `resume_at`); to replay one after a reopen, `scan` it.

| Item | Description |
|---|---|
| `region.read_stream(range) -> Result<ReadStream>` | The bytes of `range` (region offsets, any start and end) as a stream of owned chunks in order, with the default `StreamOptions` (a background stream). On an append region only the durable prefix as of the call is read (`range` clamped to `durable_through()`; empty: an empty stream). On a page region it is no snapshot: a write made while streaming may show in it, or be torn across a chunk, as in a scan. Refused `NotWritten`: `OutOfBounds` (`range` reversed or past `len()`), `NotPositioned` (an append region after a reopen, before `resume_at`), `StaleGeneration` or `NotReady` (recycled or released), `PoolExhausted` (too few buffers free under the pool's background cap), `InvalidOptions`; `Io` if its queue could not be made. |
| `region.read_stream_with(range, StreamOptions)` | With options. |
| `region.stream_range(range) -> Result<StreamRange>` | `range` as one range for `prefetch`, checked now as `read_stream` checks it (an append region's clamped to its durable prefix as of this call). |
| `store.prefetch(&[StreamRange], StreamOptions) -> Result<ReadStream>` | Several ranges of this store's regions as one stream on one queue: each range in the order given, each in offset order (`Chunk::range_index` says which; overlapping ranges are read twice; no range, an empty stream). Each region's gate is checked again here and as the stream reads it: a retire ends the stream before any more of that region's reads are delivered. Refused `NotWritten`: `ForeignPosition` (a range of another store, or of another open of this one), `StaleGeneration`, `NotReady`, `PoolExhausted`, `InvalidOptions`; `Io`. |
| `StreamOptions` | `with_depth(n)`: reads in flight, 1 to `MAX_DEPTH`. `with_lend(n)`: chunks the caller may hold at once, at least 1. Both must also fit the buffers a stream may hold, half of `buffers_per_class`: given alone, up to 15 of either with the default 64 (a refusal names the most that fits). With neither set the stream takes up to 8 of each (fewer when fewer buffers are free under the pool's background cap); with either set the other defaults to it and the stream takes exactly `depth + lend + 1` buffers or is refused. `with_class(IoClass)`: `Background` (the default: `background_io` requests, paced while the device's commits are active) or `Read` (`max_io` requests, unpaced, for a read its caller waits on). |
| `ReadStream` | An `Iterator` of `Result<Chunk>`. A range the device cannot read is one `Corruption { MediaError }` item naming it, and the stream goes on. A `next()` while every one of its `lend` chunks is held returns `NotWritten(TooManyInFlight)` and the stream goes on: drop a chunk, then call it again. Ended by a retire of its region (`StaleGeneration` if recycled, `NotReady` if released: restart it), by an error, or at its end. `cancel() -> Result<()>`: nothing more submitted, the reads in flight waited for, every buffer not lent back to the pool at once. Dropping it does the same. It holds a clone of its store, so the store's clean close waits for it. Not `Send` (its queue is the thread's). |
| `Chunk` | Owns a pool buffer, given back when it drops (to its stream while the stream lives, else to the pool). `offset()` (the region offset of `bytes()[0]`), `range_index()` (its range's index in `prefetch`'s ranges; 0 for a region's own stream), `bytes()`. `Send`: a worker thread may hold and drop it. |

A `Background` stream between `next()` calls keeps the charges of reads completed but not yet collected, which count against its device group's pacing budget: collect promptly, or use `Read` for a stream its caller waits on.

---

## 18. Export and import

`Store::export` pushes a store's regions, their attributes and their bytes, in order, to a sink: for backup, restore and replication shipping. How the stream travels is the caller's: store-io does not frame it, but provides the framing records and two reference sinks. Export shares `copy_store`'s plan, so every refusal and every volume fact is decided once, before the sink is called. A media error fails the export at once: a backup never has a silent hole.

| Item | Description |
|---|---|
| `store.export(&mut dyn ExportSink) -> Result<ExportReport, Box<ExportError>>` | Every region, in the store's order. |
| `store.export_with(&mut dyn ExportSink, ExportOptions)` | The regions the options name. The sink is told `begin(&ExportHeader)`, then per region `region(&RegionInfo)`, its bytes through `data(Chunk)` and `end_region()`, then `finish()`. Refused before the sink is called: `NotWritten(InvalidOptions)` (a region named twice or unknown, a depth out of range, or on a writable open a region only a read-only open exports: one of a stale page, possibly superseded, or at risk), `NotWritten(NotReady)` (an unavailable region or an entry that does not decode, unless `accept_stale_pages`; a shadow region always), `NotWritten(Frozen)` (a stale or lost table page, unless `accept_stale_pages`), `NotWritten(TooLarge)`, `NotWritten(StaleGeneration)`, `NotWritten(PoolExhausted)`; `Io`. At a region's turn it must still be the planned one (`StaleGeneration` if recycled, `NotReady` if released). |
| `ExportOptions` | `regions: Option<Vec<String>>` (by name, each once, at least one; `None`: every region, in the store's order; the volume-wide refusals stand whatever it names), `depth: Option<usize>` (the stream's reads in flight), `accept_stale_pages: bool` (export a damaged table as far as it can be, as `CopyOptions::accept_stale_pages`; what is left out is in the header's facts; a region of a stale page is exported in full, and only from a read-only open), `accept_older: bool` (export a log or page region that `may_be_older()` as it is; without it, `NotWritten(MayBeOlder)`). |
| What each kind exports | A positioned append region its durable prefix; an unpositioned one (any reopened store) its whole data area, as read, with no durable length; a page region its data area, as read (on a writable store, bytes perhaps not yet durable: the header says the store was writable); a slot its committed object, as one chunk; a region of a stale page its whole capacity and its extra extent. Sizes are fixed at the plan. |
| `ExportSink` (trait) | `begin(&ExportHeader)`, `region(&RegionInfo)`, `data(Chunk)` (the region's next bytes, contiguous from offset 0 of its stream; the sink owns the chunk and may keep up to the header's `lend - 1`), `settle()` (provided: called when the export needs a buffer and the sink holds every one lent; drop the chunks no longer needed, else the export fails `TooManyInFlight`), `end_region()` (the region counts as exported once it returns `Ok`), `finish()`. Each returns `Result<(), SinkError>`. Pacing is invisible to it: the export's reads are paced by its own call. |
| `ExportHeader` | `region_count`, `block_size`, `facts: VolumeFacts`, `writable`, `lend`, `total` (an upper bound on the bytes a restore into a new store of the default geometry takes). `to_bytes()` and `from_bytes()`: format `exportinfo`'s header and lists, sealed by a CRC-32C, for a caller's own framing ([FORMAT](./FORMAT.md)). |
| `VolumeFacts` | What the plan found about the volume as a whole, so a restore never hides a loss: `omitted` (entries left out), `lost_pages`, `stale_pages`, `verified_up_to` (each region exported in full, with the data size its entry records), `superseded`. |
| `RegionInfo` | `name`, `kind`, `generation`, `tag`, `cap`, `fill: FillPattern` (`Zeros` or `KeyedV1`; `is_zeros()`), `fill_key`, `block_size`, `data_size`, `durable_len` (a positioned append region's durable length as exported), `object_len` (a slot's committed object's length, `Some(0)` for an empty one), `full_copy`, `superseded`, `maybe_older` and `next_used` (a log or page region that may be an older generation than its last; one whose next generation's number is left out at its next recycle). `stream_len()`: the bytes its data in the stream holds. `validate(block_size)`: checks it as untrusted input (`NotWritten(InvalidOptions)` at the first failed check). `to_bytes()` and `from_bytes(bytes, block_size)` (decoded, then validated): the region record of format `exportinfo`. `to_bytes()` gives a `Vec<u8>` and `from_bytes` takes the same bytes: store the length with them, a later record may be longer. |
| `ExportReport` | `regions` (exported: counted once `end_region` returned `Ok` and, through a reference sink, once the sink made it durable), `bytes` (accepted by `data`), `region` and `offset` (where it stopped), `maybe_older` (the slots, and with `accept_older` the logs and page regions, by name, that may be older than their last version: an import's logs and page regions say so too, its slots do not), `writable`, `complete` (every region ended and `finish` returned `Ok`), `facts`. |
| `ExportError` | `error` (why it stopped: `Io` for a sink's `SinkError::Io`, `NotWritten(Interrupted)` for another sink error), `sink: Option<SinkError>`, `report` (`complete` false). |
| `SinkError` | A sink's or source's refusal, without payload: `Io(OsError)`, `Refused` (out of order, or past what it was told), `Other(u32)` (the caller's own code). |
| `file_sink(dir, FileSinkOptions) -> Result<FileSink>` | An export written to the existing, empty directory `dir`: one data file per region (`region-00000.data`, ..., named by index, never by the region's name) and a `regions.info` record (`REGIONS_INFO`, format `exportinfo`: the header, the facts, every region's attributes and a CRC-32C of each 1 MiB span of each file). **Restorable only once the export returned `Ok`**: `regions.info` is written, flushed and its directory synced only at `finish`. What it is pushed is checked (order, each region's info, each chunk's place and length, the header's counts); any refusal is sticky. `NotFound` if `dir` does not exist, `NotWritten(InvalidOptions)` if it is not empty, `Io`. It makes no class decision and asks no drive for its health: the drive under `dir`, or a folder that a cloud program syncs, is the caller's to judge. Not `Send`. |
| `FileSinkOptions` | `store: StoreOptions` (its pacing on the target's device group: the background fields; it writes at most 1 MiB at once), `sync_batch` (region files synced together, then the directory: a region counts as exported only once its file is synced; 1 syncs each at its `end_region`; at most 256; 0, the default: 32). |
| `store_sink(to, StoreSinkOptions) -> Result<StoreSink>` | An export restored straight into a new store in `to` (made if missing; it must hold no store; its copy lock held until the sink drops), with no files between: each region rebuilt as `import` rebuilds it, the store renamed into place only once `finish` returned `Ok`, so after a crash `to` holds nothing or the whole store. `restored() -> &[RegionInfo]` (an append region restored opens unpositioned: its `durable_len` is the caller's `resume_at`), `header() -> Option<&ExportHeader>` (its facts say what the export left out), `is_complete()`. `AlreadyExists`, `Locked` (another copy, import or sink into it runs), `Io`. Not `Send`. After `AlreadyExists` or `DurabilityUnknown` the store is not proved to be there: keep the source and use another, empty directory ([Guide, section 14](./GUIDE.md#14-stores-made-before-05)). |
| `StoreSinkOptions` | `store: StoreOptions`: the new store's options (its trust and pacing among them); its block size and region capacity are the export's. |
| `import(&mut dyn ImportSource, to, ImportOptions) -> Result<ImportReport, Box<ImportError>>` | Imports an export into a new store in `to`, whose directory must hold no store: built under a temporary name and renamed into place only when whole and durable, so after a crash `to` holds nothing (import again) or the whole store. The store is closed; the caller opens it. Everything the source yields is untrusted and checked: `NotWritten(InvalidOptions)` for a header or region the target cannot take (`RegionInfo::validate`, a name twice, sizes past the header's total), bytes out of order, short or long, or the wrong number of regions; `NotWritten(Misaligned)` if the target's device needs larger blocks than the export's; `NoSpace` if the target's free space is short of the header's total (nothing written); as `copy_store` for the target directory (`AlreadyExists`, `Locked`, `Io`, `NotWritten(SwapPending)`); `DurabilityUnknown` if the rename or the directory sync after it failed. After `AlreadyExists` or `DurabilityUnknown` the store is not proved to be there: keep what it was made from and import again into another, empty directory ([Guide, section 14](./GUIDE.md#14-stores-made-before-05)). |
| `ImportSource` (trait) | `header()`, `next_region()` (`None` after the last), `read(&mut [u8]) -> usize` (the current region's next bytes; 0 at its end); each `Result<_, SinkError>`. A caller's own source, framed with `ExportHeader::to_bytes` and `RegionInfo::to_bytes`, or a `FileSource`. |
| `file_source(dir, FileSourceOptions) -> Result<FileSource>` | The export a `file_sink` wrote into `dir`, read back for `import`: every span of every data file checked against its CRC-32C before its bytes are handed out (`Corruption(Metadata)` otherwise). `NotFound`, `Corruption` if `dir` holds no `regions.info` (not a finished export), `Io`. An export written by a newer store-io in a layout this one does not read is `Unsupported(FormatVersion)`, not damage: read it with that version. Not `Send`. |
| `FileSourceOptions` | `store: StoreOptions`: its pacing on the source's device group. |
| `ImportOptions` | `store: StoreOptions`: the new store's options; its block size and region capacity are the export's. |
| `ImportReport` | `header`, `regions` (each imported, as the source described it: an append region's `durable_len` is where its restored writer resumes), `bytes`, `index` and `region` (where it stopped), `complete` (the store was renamed into place). |
| `ImportError` | `error`, `source: Option<SinkError>`, `report`. Nothing renamed into place, except after a `DurabilityUnknown` from the directory sync that follows the rename: the store is then under the target name and `complete` is still false. `ImportError::from_error(Error)`: one that stopped before its source was asked anything. |

G21 gates an export to `FileSink` at 80% or more of fio reading and writing the same device at once (CI).

---

## 19. Copies that share blocks

| Item | Description |
|---|---|
| `CopyOptions::share: ShareBlocks` (`with_share`) | `copy_store` with each region's data area sharing the source's blocks where `share` asks for it and they can be shared (XFS with reflink, btrfs; D-198). Shared only from a format-2 source closed cleanly, not frozen, with nothing left out, lost, stale, copied in full or possibly superseded, whose file system's clone block divides the store's block, into a target on the same file system; and only for a region whose data is written throughout (no hole, no unwritten extent: else that region is written). Slots' objects and header blocks are always written. Shadow regions are never shared (written with `Prefer`; with `Require` the store is refused `NotWritten(NotReady)` naming the region, before anything is created). The shared ranges are durable before each region's header. With `Require`: `NotWritten(NotReady)` for a source whose blocks cannot be shared, `Unsupported { what: Clone }` where the file system or the target's place cannot share them; with either, `Unsupported { what: Clone }` for a clone after the first that finds no sharing, `NoSpace` or `Io { op: Clone }` for a clone that failed. |
| `ShareBlocks` | `Never` (the default: every byte written), `Prefer` (shared where the source and the file system allow it, else written, also every region once the first clone is refused), `Require` (shared, or the copy is refused). |
| `store.report().shared()`, `shared_bytes` | Whether the container may share blocks with another file (`SharedExtents`: `NotAsked`, `No`, `Yes`, `Unknown`; `Undetectable` is for a caller's own evidence, never reported by the engine), asked at a writable open on a file system that can share blocks and does not copy on write anyway; the bytes in shared extents where the platform counts them. The finding is part of the report's evidence (`FsFacts::shared`), so `decide` on that evidence gives the store's own class. Sharing that may exist caps the class at `FlushRequired`: an overwrite of a shared block allocates. A clone made while the store is open is not seen until the next open. |
| `store.unshare() -> Result<UnshareReport>` | Gives the container blocks of its own where it shares them (a reflink copy, a range clone), the bytes unchanged, so later overwrites there no longer allocate; after one that reports `shared_after == No`, the next open can decide the class again. Runs in pieces as a background call on the store's device group; allocates, so can run out of space; a failure part way leaves the bytes as they were, and what was unshared before it is made durable. Where the file system never shares or copies on write anyway (ext4, NTFS and FAT among them) it does nothing, returns `Ok` and reports `NotAsked`. `NotWritten(ReadOnly)`, `Poisoned`, `Unsupported { what: Unshare }`, `NoSpace`, `DurabilityUnknown` (the flush failed: poisoned), `Io`. |
| `UnshareReport` | `shared_after: SharedExtents`, `shared_bytes_after: Option<u64>`, `unshared_bytes` (the bytes the unshare ran over). |

Sharing costs both stores: a shared copy is no protection against losing the source's media (both name the same blocks, and the source's shared data is never read, so a block the device can no longer read is not found by the copy), and on a file system that does not copy on write (XFS) each store's next writable open finds the sharing and runs at `FlushRequired` at most until `unshare`.

---

## 20. What may grow

### What the promise will cover

From 1.0, the SemVer promise covers the `store-io` crate: every item its root and its `submit`, `observe` and `evidence` modules export, the errors they return, and the container format.

It does not cover `store_io::engine`, or the other crates (`store-io-core`, `-engine`, `-format`, `-platform`, `-buf`, `-posix`, `-win`, `-sim`, `-conformance`). They are the parts `store-io` is built from, released together under one version, and a minor release may change them. If you use one directly, to write a platform backend or a test on the simulator, pin it exactly (`=1.2.3`).

Outside it too is all that the feature `engine` adds: `store_io::engine`, `NativePlatform`, `Store::engine()` and the conversions between a `Store` and the engine's. The feature is off by default.

A type of those crates that `store-io` exports is covered as exported there, with every method it gives you: `AppendRegion`, `Submitter` and `StoreOptions` are the engine's own types under `store-io`'s name.

`dev/api.txt` lists all that is covered, every item with its signature, on Windows, Linux and macOS. `dev/tools/api_names.py` writes it from the compiler's own output, and CI fails when the code and the file differ, or when a signature names a type of ours you could not name. What it names and you never do: the bounds on the parameters that names like `AppendRegion` and `ReasonSet` fix. What is hidden from the documentation (`#[doc(hidden)]`: hooks and settings for store-io's own tests) is in neither the list nor the promise, and neither is unwind safety (`UnwindSafe`): a later option may hold a handle that has none.

### What a version number will say

From 1.0:

| Release | May | Will not |
|---|---|---|
| Patch (1.2.**3**) | Fix a fault; judge a drive or a folder more strictly (below) | Add to the interface, raise the minimum Rust version, write anything into a store that the patch releases before it cannot open |
| Minor (1.**3**.0) | Add to the interface; deprecate; raise the minimum Rust version; offer something new in the container format to those who ask for it by an option | Remove or change what is covered; stop opening a store that an earlier 1.x wrote |
| Major (**2**.0.0) | Remove what is deprecated and change what is covered | Leave a store behind: it will open those of 1.x, or come with a way to move them |

- **The minimum Rust version** (`rust-version` in `Cargo.toml`, 1.85 today, the same for every crate of store-io) is what CI builds and tests with on Linux, macOS and Windows. A new one will have been stable for six months at least, and the changelog names it.
- **Something deprecated** keeps working until the next major release, and its note says what to use.
- **Integrity comes before a promise of behaviour.** When store-io learns that a kind of drive, driver, file system or folder does not keep what it says, any release may give it a weaker class or refuse it for writing, a patch release too. The changelog says so first, a store that is there still opens read-only and can be copied, and the override remains (`Trust`). In the same way a call may return an error where it returned a success that was not true.
- **Not covered:** the wording of an error, a report or the command-line tool's text; which `Error` variant an operating system's failure becomes, where the documents name none; speed; how many threads, files or bytes of memory a store uses; the names of files store-io keeps beside a store while a copy or swap runs.

### Types that may gain members

Option and report structs, and enums, are `#[non_exhaustive]`: a later release can add a field or a variant without breaking your build. Build them from `default()` (or `new`) and the `with_*` methods, and end a pattern on one with `..`. The options are `Clone`, not `Copy`. So are the reports and what they hold, `ReadOnlyReason` too, and `ErrorContext` and `FirstCause`. The small values are `Copy` (ids, positions, receipts, `Packed`, and the enums whose variants carry nothing or a number): what those gain stays a number.

A `match` on such an enum needs a wildcard arm. Make it the safe side: treat a case your version does not know as weaker than any you do, though it may not be.

| Enum | Ask this, and it stays right | A wildcard arm |
|---|---|---|
| `DurabilityClass` | `at_least(DurabilityClass::FlushRequired)`, `needs_flush()` | as `Unsafe` |
| `ReceiptLabel` | `is_backed()` | as `Overridden` |
| `DurableOpen` | `proceeds()` | refuse |
| `FillPattern` | none: match the patterns you can write | refuse the region. `is_zeros()` being false does not say which pattern it is |
| `RegionKind` | | not your region: leave it alone |
| `Error` | | as `DurabilityUnknown`: what was written may or may not be there |

The fields of a variant are fixed, except where its own pattern must end with `..` (the compiler says so): those of `Error` without a `ctx` or `first` (which can grow themselves), of `Repair`, of `CopyProblem`, `CheckLimit::Format1` and `ScanItem::Unreadable`. What a later release has to add to another one goes into the struct that carries it, or into a new variant. `Error::Locked` has no fields and gets none; `ScanItem::Data` is a range's bytes and where they start, and stays that.

These cannot grow, and why:

| Type | Why there is no other case |
|---|---|
| `ScanItem` | The device gave a range's bytes, or it did not. What there is to say of a range not read goes into `Unreadable`'s fields (its pattern ends with `..`). |
| `evidence::Tri` | A fact is so, is not so, or could not be read. A fact with more answers has a type of its own, as `SharedExtents` does. |
| `ByteRange` | A start and an end. |
| `OsError` | What an operating system reports of a failure: one number, and whose numbering it is (`OsErrorSource`, which can grow). |
| `CertId` | The number of a certificate on store-io's list, or one you choose for an attestation. What either says is not in it. |

### Traits you implement

| Trait | What will not change |
|---|---|
| `ExportSink`, `ImportSource` | Called only from the thread that called the export or import, one call at a time: neither `Send` nor `Sync` is asked, and one may borrow. Passed as `&mut dyn`. Chunks are owned: one may outlive the call it came in. Errors are `SinkError`, which can grow. |
| `Registrar` | `Send + Sync`, held as `Arc<dyn Registrar>`: called from whichever thread maps or drops an arena. Its calls cannot fail. |

A method added to one of them later has a default, so your implementation keeps compiling.

---

## 21. The report, field by field

`store.report()` returns what the open found: `StoreReport`. It never changes afterwards; what a repair or a release changed since is in the calls named here.

| `StoreReport` | |
|---|---|
| `evidence: Evidence` | What the platform read of the device, below. |
| `decision: ClassDecision` | The class decided from it; `needs_flush()` tells whether durable writes flush. |
| `block_size`, `table_capacity`, `format` | The block (slot) size in bytes, the regions the table holds, the container format (1 or 2). |
| `volume: VolumeId`, `owner_generation` | The store's identity, and this open's generation (0 when read-only). |
| `read_only` | Opened read-only. |
| `io: IoPath` | The kernel interface and why, as of the open. Now: `store.io_path()`. |
| `flushes_in_flight` | Flushes run at once, as far as the store and platform allow. |
| `adjusted: Vec<AdjustedOption>` | Deprecated: the printed report names these options, 1.0 refuses them, and this goes then. The `StoreOptions` given with a value outside their range: `option` (the field's name), `given`, `used` and `allowed` (smallest and largest). Empty when every value was used as given. From 1.0 on `create` and `open` refuse such a value. |
| `unavailable: Vec<UnavailableRegion>` | Regions the open could not use. Now: `store.unavailable_regions()`. `Unavailable::corruption_kind` is what a lookup of one reports. |
| `shared()`, `shared_bytes` | Shared blocks ([section 19](#19-copies-that-share-blocks)). `SharedExtents::may_share` is true for `Yes`, `Unknown` and `Undetectable`. |
| `numa: NumaReport` | Where the pool and the flush thread were placed. |
| `metadata: MetadataReport` | What the open found in the metadata, next (format 1: only `retried_reads`). |

| `MetadataReport` | |
|---|---|
| `clean_close` | The last writer closed cleanly. |
| `stale_pages`, `lost_pages` | Table pages whose newest copy is damaged (their regions read-only), and those with no usable copy (their regions unknown). Either freezes allocation. |
| `frozen` | Allocation was frozen at the open. Now: `store.frozen()`. |
| `volume_stale` | The volume record's newest copy was damaged; a writable open replaces it. |
| `healed: Option<Healed>` | The one metadata write a crash left torn, which this open rewrote: `VolumeRecord` or `Page(p)`. |
| `read_only_reason` | Why a writable open was made read-only, if it was (`ReadOnlyReason`: `DamagedMetadata`, `NewerFeature`, `SmallBlocks`). |
| `retried_reads` | Metadata pairs read a second time because a read failed. |
| `damaged_slots: Vec<DamagedSlot>` | Every damaged slot: its pair (`page`, `None` for the volume record), `slot_b`, and `damage` (`SlotDamage::Older`, `InFlight` or `Damage`). |
| `invalid_entries` | Table entries whose kind or name do not decode (`EntryAt`: `page`, `seq`): their space stays reserved. |
| `extra_extents` | Extents a region's header lists past its entry's count (`ExtraExtent`: `region`, `offset`, `len`) (a growth cut short); not part of the region. |
| `superseded` | Regions that may read another region's bytes; read-only. |
| `shares_reserved` | Regions an unavailable region's span overlaps. |
| `stale_page_agreement` | For each stale page (`StalePage`: `page`, `headers_agree`), whether every region header on it agrees with its entry. Agreement does not prove that nothing was lost. |
| `lost_header_writes` | Regions whose header pair shows that a newer version may have been written and cannot be read (its slot is damaged): the readable one is served. |
| `shadow_rollbacks` | Shadow regions served from an older root ([section 15](#15-shadow-regions)); never cut. |
| `truncated` | One of `invalid_entries`, `extra_extents`, `superseded`, `shares_reserved`, `stale_page_agreement`, `lost_header_writes` was cut at 256 items. The other lists are whole. |

`Evidence` is what a class rests on. Every fact that could not be read says so (`Tri::Unknown`, `None`, 0), and an unknown never raises the class: without the mount options or the file flags the store is `Unverified`, any other gap leaves a rule unproved ([Durability](./DURABILITY.md), sections 4 and 5).

| `Evidence` | |
|---|---|
| `platform`, `kernel`, `privilege`, `hypervisor` | Where it was read: `PlatformKind`, the kernel version, `Privilege::Full` or `Unprivileged`, the `Hypervisor` if one is detected. |
| `stack: Vec<StackLayer>` | The layers from the file system down to the device: `Linear`, `Crypt`, `Thin`, `WriteBackCache`, `Mirror`, `ParityProtected`, `ParityUnprotected`, `WriteBehind`, `Loop`, `Dedupe`, `VirtualDisk`, `Filter`, `Pool`. |
| `missing: MissingSet` | What could not be obtained. |
| `timings: Timings` | Not filled by any platform yet (all `None`); advisory, never part of the decision: `flush_idle_ns`, `flush_loaded_ns`, `fua_extra_ns`, `flush_blocks_writes_pct`. |
| `device: DeviceFacts` | `model`, `firmware`, `capacity` (bytes, if known), `bus` (`Bus`), `internal`; the cache: `cache_present`, `cache_enabled`, `os_cache_mode`, `os_flush_supported`, `user_power_protection` (Windows' "turn off write-cache buffer flushing"), `backup_failed`, `fua_supported`; sizes in bytes: `logical_block`, `physical_block`, `optimal_write`, `max_transfer`; `atomic` (`AtomicFields`: NVMe's `awupf`, `nsabp`, `nawupf`, `nabspf`, `nabo`, raw); `numa_node`, `multi_controller`, `identity`, `members`. |
| `fs: FsFacts` | `kind` (`FsKind`); what weakens it: `data_journal`, `no_barrier`, `sync_disabled`, `weak_error_mode`, `transformed` (compressed, or encrypted in software); `cow`, `shared`; `sync` (`SyncProgram`: whether a cloud program syncs the folder); what it supports: `direct_io`, `full_flush` (macOS), `dir_flush`; `os_atomic_unit`, `dio_mem_align`, `dio_offset_align` in bytes; `device`. |

### The report as JSON

`report.to_json()` is the report as JSON text, for a program to store and read; `probe(..)`'s `Probe::to_json()` is the part a probe knows, and `store-io probe --json <dir>` and `store-io info --json <store>` print them. Any JSON reader reads it; store-io has none.

- The first key, `report`, is the form's number: 1. While it is 1, keys and words are only ever added. Skip what you do not know.
- `StoreOptions` used otherwise than given are not in it: the printed report names them, and 1.0 refuses them.
- What is not known, or what there is none of (the certificate of a class that rests on evidence, the generation of a read-only open), is `null`: never left out, never a guess. A fact that was looked for and is not so is `false`.
- What names a drive, a folder or a region is `null` too, and its key is listed under `withheld`, for such a text is easily passed on. `to_json_with_names()` and `--names` tell it. The store's own random id is always told, so two reports of one store can be seen to be of one. So are the drive's model and firmware, as the drive gives them, unless the text holds a name of the drive that store-io has read: a serial number in there that it could not read elsewhere is not recognised.
- Sizes are bytes. A number above 2^53 is possible in principle: read numbers as 64-bit integers. A certificate's number and a file system's device number are text (`"0x..."`).

| Key | Value |
|---|---|
| `report`, `kind`, `store_io`, `withheld` | 1; `store` or `probe`; the version of store-io that wrote it; the keys left out, each once: `device.model`, `device.firmware`, `device.disks.node`, `device.disks.names`, `device.members.node`, `device.members.names`, `filesystem.device`, `filesystem.sync_program`, `store.unavailable.name`, `store.metadata.shadow_rollbacks.name`. |
| `class.class` | `power-safe`, `flush-required`, `unverified`, `unsafe`. |
| `class.durable_open` | `allowed`, `overridden`, `refused-unsafe`, `refused-unverified`. |
| `class.label`, `certificate`, `overridden` | `evidence`, `certified`, `attested`, `overridden`; the certificate's number with the second and third; the reasons overridden with the last. |
| `class.reasons` | Any of `fs-unsafe`, `fs-unqualified`, `data-journal`, `no-barrier`, `sync-disabled`, `inode-flags`, `weak-error-mode`, `flush-suppressed`, `flush-unsupported`, `user-power-protection`, `parity-write-hole`, `write-behind`, `cache-layer`, `allocating-layer`, `hypervisor`, `filter-driver`, `untrusted-bus`, `backup-failed`, `cache-state-unknown`, `full-flush-unsupported`, `device-not-internal`, `remote-target`, `storage-pool`, `mount-unread`, `certificate-differs`, `synced-folder`. |
| `class.missing` | Any of `identify`, `smart`, `cache-presence`, `cache-enabled`, `os-cache-mode`, `atomic-fields`, `dio-alignment`, `stack`, `mount-options`, `inode-flags`, `page-cache`. |
| `class.power_safe_candidate` | `true` or `false`. |
| `system.platform`, `kernel` | `linux`, `windows`, `macos`, `sim`; the kernel's version as text. |
| `system.hypervisor`, `privilege` | `kvm`, `hyper-v`, `vmware`, `xen`, `nitro`, `other`, or `null` if none was detected; `full` or `unprivileged`. |
| `device` | `DeviceFacts` under its own names: `model`, `firmware`, `capacity`, `internal`, `cache_present`, `cache_enabled`, `os_flush_supported`, `user_power_protection`, `backup_failed`, `fua_supported`, `logical_block`, `physical_block`, `optimal_write`, `max_transfer`, `numa_node`, `multi_controller`, and `atomic` with `awupf`, `nsabp`, `nawupf`, `nabspf`, `nabo`. |
| `device.bus`, `os_cache_mode` | `nvme`, `sata`, `scsi`, `usb`, `virtual`, `remote`, `ram`; `write-back`, `write-through`. |
| `device.disks`, `disks_complete`, `members` | `identity` and `members`: each disk with `node` (where the system has it, as text) and `names` (what it calls itself: serial numbers and the like). `members` is `null` where there are none to read. |
| `filesystem.kind` | `raw`, `ext4`, `xfs`, `ntfs`, `refs`, `apfs`, `hfs`, `btrfs`, `zfs`, `bcachefs`, `f2fs`, `ntfs3`, `tmpfs`, `fuse`, `network`, `overlay`, `fat`, `passthrough`, `sim`, `other`. |
| `filesystem` | `FsFacts` under its own names: `data_journal`, `no_barrier`, `sync_disabled`, `weak_error_mode`, `transformed`, `cow`, `direct_io`, `full_flush`, `dir_flush`, `os_atomic_unit` (0: none), `dio_mem_align`, `dio_offset_align`, `device`. |
| `filesystem.shared` | `not-asked`, `no`, `yes`, `undetectable`. |
| `filesystem.synced`, `sync_program` | Whether a cloud program syncs the folder, and which. |
| `stack` | The layers in order: `linear`, `crypt`, `thin`, `write-back-cache`, `mirror`, `parity-protected`, `parity-unprotected`, `write-behind`, `loop`, `dedupe`, `virtual-disk`, `filter`, `pool`. |

A store's report goes on with `store`:

| Key in `store` | Value |
|---|---|
| `volume`, `format`, `read_only`, `block_size`, `table_capacity`, `flushes_in_flight`, `shared_bytes`, `retried_reads` | As in the tables above. |
| `owner_generation` | This open's generation; `null` when read-only. |
| `io` | `interface` (`io-uring`, `synchronous`, `iocp`, `simulator`, `other`), `reason` (a sentence for people: its words may change), `fallbacks`. |
| `numa` | `policy` (`off`, `device-node`), `node`, and `arena` and `flush_thread`, each with `state` (`not-asked`, `no-node`, `no-thread`, `unsupported`, `placed`, `failed`), `node` and the system's `code`. |
| `unavailable` | Each with `id`, `name`, `kind` (`append`, `page`, `slot`, `shadow`), `reason` (`container-short`, `header-unreadable`, `header-invalid`, `header-mismatch`, `header-released`, `entry-invalid`, `extents-invalid`, `overlaps`, `name-taken`), and `needed` and `actual` of a container too short. |
| `metadata` | `null` of a format-1 store, else `MetadataReport` under its own names: `clean_close`, `frozen`, `volume_stale`, `stale_pages`, `lost_pages`, `superseded`, `shares_reserved`, `lost_header_writes`, `truncated`; `invalid_entries` (`page`, `seq`); `extra_extents` (`region`, `offset`, `len`); `stale_page_agreement` (`page`, `headers_agree`). |
| `metadata.healed`, `read_only_reason` | An object with the `page` healed, `null` for the volume record; `damaged-metadata`, `newer-feature`, `small-blocks`. |
| `metadata.damaged_slots` | Each with `page` (`null`: the volume record), `slot` (`a`, `b`) and `damage` (`older`, `in-flight`, `damage`). |
| `metadata.shadow_rollbacks` | Each with `id`, `name`, `version`, `loss` (`lost`, `possibly-lost`, `none-lost`), `lost_version` and `cause` (`unclean-stop`, `decayed`). |

---

## 22. The observer

Built with the `observe` feature, `store.observe()` returns a `store_io::observe::Snapshot` of the store's counts and times. Without it the same calls compile, `observe::enabled()` is false and every count is 0.

| Item | Description |
|---|---|
| `snapshot.counter(Counter) -> u64` | Exact: `Writes`, `WriteBytes`, `Reads`, `ReadBytes`, `Barriers`, `Flushes`, `Splits`, `Refused`, `MediaErrors`, `Dependencies`. |
| `snapshot.stage(Stage) -> &Histogram` | Times of `Write`, `Read`, `Barrier`, `Flush`, `SlotCommit` or `Provision`, one span in `SAMPLE` (64) timed. |
| `histogram.quantile_ns(q) -> Option<u64>` | The upper bound of the bucket holding quantile `q` (0 to 1), in nanoseconds; `None` without samples. |
| `histogram.samples()`, `histogram.buckets()` | How many spans were timed, and the counts themselves: bucket `b` holds the times below `observe::bucket_upper_ns(b)` and not below the bound of `b - 1`. How many buckets there are may change. |

---

<div align="center"><sub>Apache-2.0 OR MIT &middot; &copy; 2026 James Gober</sub></div>
