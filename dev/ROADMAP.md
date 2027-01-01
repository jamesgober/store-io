# store-io &mdash; Roadmap

> Path from scaffold to 1.0 (the stable API and container format), with power-cut certification in 0.9, before it. Hard parts are front-loaded; each phase has hard exit criteria, and every exit gate needs the maintainer's approval.
>
> **Anti-deferral rule:** no listed task moves to a later phase unless this file records the move and the reason.

---

## v0.1.0 &mdash; Scaffold (DONE)

- [x] Repository, crate name reserved, dual license, REPS, directives, CI (Linux, macOS, Windows on stable and MSRV), audit and deny.
- [x] No public API: the surface is designed in phase 1 and lands from phase 2.

---

## Phase 0 &mdash; Research (DONE)

Catalogue every file-management and I/O method on every target platform, source or measure its real cost and guarantee, then choose the best mechanism for every (platform x device class x operation) cell.

Research tracks, one note each:

| Track | Scope |
|---|---|
| R1 | Linux interfaces: pread/pwrite families and every `RWF_*` flag, O_DIRECT/O_DSYNC, fsync/fdatasync/sync_file_range/syncfs, io_uring setup flags, registered buffers and files, linked SQEs, MSG_RING, `uring_cmd`, io-wq, every fallocate mode, statx, FIEMAP, discard and zero-out, copy and clone, openat2, O_TMPFILE, renameat2, OFD locks, cachestat |
| R2 | Windows interfaces: CreateFile flags, overlapped I/O and IOCP, IoRing versions and per-op support, FlushFileBuffers and every NtFlushBuffersFileEx mode, file-information classes, sparse/zero/trim FSCTLs, ReFS block clone, storage IOCTLs, LockFileEx |
| R3 | macOS interfaces: F_FULLFSYNC, F_BARRIERFSYNC, F_NOCACHE, F_PREALLOCATE, F_PUNCHHOLE, clonefile, renamex_np, APFS semantics |
| R4 | Device features: NVMe VWC, FUA, Flush scope, atomic-write fields, LBA formats, Write Zeroes, Deallocate, FDP, ZNS, SMART; SATA/SAS; power-loss protection and drives that lie; cloud block volumes; persistent memory and CXL |
| R5 | Submission engines: thread pools, libaio, io_uring per kernel tier, NVMe passthrough, SPDK, IOCP, IoRing, macOS; QD1 latency, IOPS per core, CPU per I/O, privilege, availability |
| R6 | Durability semantics per filesystem and stacked layer, fsync error semantics, directory and rename durability, virtualisation |
| R7 | Buffer management: alignment, registration limits, huge pages, NUMA, owned-buffer completion models, DMA safety under cancellation, sensitive buffers |
| R8 | Space management: preallocation, pre-zeroing, write-zeroes, recycling, hole punching, discard, thin provisioning, ENOSPC behaviour |
| R9 | Small-object commits and copy-on-write: rename protocols, A/B headers, double-write, RWF_ATOMIC, reflink |
| R10 | Crash-consistency research and tools: ALICE, CrashMonkey/B3, Chipmunk, LazyFS, dm-log-writes, dm-flakey/error/dust, power-cut rigs |
| R11 | Deterministic simulation: FoundationDB, TigerBeetle VOPR, madsim, shuttle, loom; modelling device caches and crash states |
| R12 | Existing Rust crates: io-uring, rustix, libc, nix, windows-sys, compio, tokio-uring, glommio, monoio, memmap2, fs4, fsys |
| R13 | Prior art: PostgreSQL, SQLite, RocksDB, InnoDB, SQL Server, Seastar, TigerBeetle, LeanStore, DuckDB, ClickHouse, Kafka, etcd/bbolt |

Then a critic pass over every track, and a synthesis with seven matrices: durability primitive, submission engine, provisioning and space, small-object commit, device feature, crash-testing tool, crate.

Progress: all thirteen tracks written; an independent critic pass (a second model) adjudicated every cross-track conflict against kernel and driver source; the synthesis maps every requirement and proposes 37 amendments to the requirements, each awaiting maintainer approval. First measurements on the development box (Windows, consumer NVMe; Linux behaviour under WSL2) are recorded.

Exit criteria:
- [x] Every number labelled.
- [x] Every requirement mapped to a chosen mechanism per platform and device class, with the rejected alternatives and the labelled fallback for each cell (64 fully, 28 pending a measurement, 3 design gaps carried into phase 1).
- [x] Critic findings resolved (dispositions recorded; two overridden by measurement).
- [x] Requirement amendments approved (37, 2026-10-09).
- [x] Baseline measurement plan written, and run where hardware exists (Windows dev box and WSL2). **Moved:** measurements that need bare-metal Linux, a power-loss-protected NVMe, a Mac or the power-cut rig move to [`dev/TODO.md`](./TODO.md). Reason: the maintainer wants a usable release before that hardware exists; those measurements gate the 0.9 certification (D-167), not the usable releases before it. Durability claims stay honest in the meantime because every receipt names its device class and evidence.
- Measurement items (all bound to the hardware above): a fio matrix (4 and 16 KiB; write+fdatasync, write+fsync, DSYNC, FUA; O_DIRECT; 1/4/16 jobs) per device class, a null_blk per-core ceiling, idle versus loaded flush cost, and the fsys baseline for every comparable operation.

---

## Phase 1 &mdash; Architecture (DONE)

`PLANNING`, `FILEMAP` (every file, every field), public API sketch in three layers (simple, batch, engine) with the `docs/GUIDE.md` outline, on-disk header formats with versioning, error model, crate layout, instrumentation stage list, harness design.

Exit criteria:
- [x] Scenario review passes: every scenario has an owning file.
- [x] Requirement traceability table (requirement, file, test).
- [x] Independent architecture critique (a second model) resolved: 4 critical and 11 major findings adopted before any engine code.
- [x] **No library code before this gate.**

---

## v0.2 &mdash; Core, simulator, conformance skeleton

Core types, errors and traits; the deterministic simulated backend with the full fault and crash model; the conformance crate skeleton; the harness skeleton with per-stage metrics.

Exit criteria:
- [x] Compile-fail suite green (no integer, sequence number or forged ticket or receipt type-checks): rustdoc `compile_fail` tests in `store-io-engine`, each with a compiling twin.
- [x] Same seed, same trace (simulator replay test with reordering and random crashes).
- [x] Every fault class detected, where an I/O layer can detect it: failed and short writes, failed flushes (kept or dropped cache), out of space, unreadable ranges and page-cache pollution each have a test. A lying flush, a lost write and a misdirected write are by nature invisible to a layer that does not frame data: they are detected by the caller's checksums, and certified against with the power-cut rig.
- [x] Mutation gate: every engine and simulator mutation in the private mutation list (37 so far, each a plausible bug) is killed by the tests. Not yet automated in CI.
- [x] loom and Miri clean: loom in CI (buffer pool, frontier, flush domain, region gate); Miri in CI on the buffer crate (all `unsafe` outside the platform FFI), clean locally on the format crate's CRC paths.

---

## v0.3 &mdash; Usable: probe, Windows, Linux synchronous tier

The first release a database can build on. Probe with evidence and classes; Windows backend (IOCP, bounded flush pool, rename and directory protocol); Linux synchronous backend (`pwritev2`, O_DIRECT, `RWF_DSYNC`, fdatasync); provisioning, recycle and release; regions; durable writes and barriers with flush sharing; A/B slots; atomic replace; ownership locks; the simple and batch API layers and `docs/GUIDE.md`.

Exit criteria:
- [x] Conformance green on NTFS (dev box) and ext4 (WSL2), plus ext4 and XFS loop images in Linux CI (`store-io-conformance`).
  GitHub's Ubuntu runners mount their ext4 root `nobarrier` (found by the probe, 2026-10-09), which store-io classes as Unsafe; Linux CI conformance therefore runs on a loop-mounted ext4 (and XFS) image with barriers on, never on the runner's root filesystem.
- [x] dm-error run in Linux CI (first run: 582 records acknowledged, the first failure `DurabilityUnknown` with errno 5 and its exact byte range, no success after it, all 582 intact after healing): a file system on a device-mapper target switched mid-run to fail every I/O; no success after the first failure, every acknowledged record intact after healing (`tests/dm.rs`, CI job "Fail-stop under device errors").
  **Moved to v0.4:** the dm-log-writes replay (crash states at every flush mark on a real kernel). Reason: it needs the xfstests `replay-log` tooling built in CI, while the same crash enumeration already runs on the simulator; the maintainer asked for a usable release first. Recorded 2026-10-09.
- [x] Barrier within 3% of the raw primitive on the dev box; no timer quantum on any path.
  - **Windows: met.** QD1 durable 4 KiB append at 1.033x raw ops/s and page overwrite at 1.001x (`harness/results/2026-10-09-windows-t-force-tm8fpz004t-after-fixes-lone.md`).
  - **Linux: moved to v0.4.** Page overwrite p50 789.8 us against 747.2 us raw on WSL2 (`harness/results/2026-10-09-linux-msft-virtual-disk.md`), against a + 2 us Linux gate. Reason: the synchronous tier issues one operation at a time; the io_uring tier and the bounded submit pool are the planned fix. Recorded 2026-10-12.
- [x] Lone-writer, concurrent-writer and caller-batch gates on the dev box; at least 20% better than fsys per comparable operation or proven at the device floor. **Moved to v0.4** for the rows that miss them; reason as above, recorded 2026-10-12. The rows are:
  - N x `append` + one `sync_through` on Windows (0.087x to 0.84x fsys);
  - Linux page batches (0.125x to 0.98x fsys);
  - Windows concurrent writers at 1, 2 and 4 (under +20%).
- [x] Certification items (power cuts, power-safe reference box, golden captures from real drives) tracked in [`dev/TODO.md`](./TODO.md).

---

## v0.4 &mdash; Linux io_uring and the engine layer

**The engine layer.** A per-thread `Submitter` with:
- owned buffers;
- `append`, `write`, `read`, `barrier`, `barrier_all`;
- `submit`, `reap` and `wait` with no timeout;
- `oldest_outstanding`;
- completions carrying the caller's tag.

It runs on every backend, and the simple and batch layers are rebuilt on top of it.

**Linux.** The io_uring tier, built into the Linux backend with store-io's own private io_uring binding (no third-party io_uring crate; Linux depends on `libc` only):
- one ring per thread;
- direct descriptors and registered buffers (registered buffers dropped, D-107: a read into one never completes on at least Linux 6.5.0 and 6.6.0, which no probe detects; recorded 2026-10-19);
- no kernel worker threads, ever: every ring read and write is non-blocking, and anything that would block runs on store-io's own path.

Linux also gets a bounded worker pool for the synchronous tier, and the tier (io_uring or synchronous) is chosen at run time and reported.

**Windows.** The `Submitter` on IOCP. IoRing was evaluated and not adopted: no gain over IOCP, and its flush blocks the submitter.

**Engine-layer flushes** run on one parked flush thread per store.

**Also carried from v0.3:**
- `cargo vet`;
- per-stage instrumentation;
- fuzz targets;
- the mutation list in CI.

Exit criteria (dispositions recorded 2026-10-19, at the v0.4.0 release):
- [x] `cargo vet` passes (CI "Security": audit, deny, vet). The observer is compiled out when off and costs at most 20 ns per operation when on (D-100: 15 ns with all 16 cores busy on Windows; WSL2 14.4 to 15.8). Fuzz targets run a CI smoke (60 s per target). The mutation list runs in CI with no survivor, invalid or missing entry (CI "Mutation").
- [x] No io-wq worker thread exists after any CI workload, on the runner's kernel, on ext4 and XFS (`dev/tools/iowq-gate.sh` in CI, with a fio control that must create them; the VM kernels run the suites, not this gate). Non-blocking fallbacks are counted (`store_io::io_uring_fallbacks()`) and reported. Punts are not allowed at all: every ring read and write carries `RWF_NOWAIT`, and the allowlist admits nothing that always punts.
- [x] dm-log-writes replay in Linux CI on ext4 and XFS: every logged prefix of a store workload, and subsets of the writes cached before each flush (all of them for runs of up to six writes, sampled beyond), every receipt checked (`tests/crash.rs`, CI "Crash replay").
- [x] 60 s idle: zero syscalls, wakeups, timers and I/O on both Linux tiers, from the moment the store is idle (`tests/idle.rs` in CI).
- [x] Conformance green on the io_uring tier (thread-owned and shared rings) and the synchronous tier on ext4 and XFS images, and on IOCP (Windows CI and the dev box), including the `Submitter` scenarios.
- [x] CI kernel matrix: conformance, the end-to-end tests and the Linux backend's tests on 5.15.150 (5.15.3 has no published build; the point release stands for the line), 6.1 and 6.6 in VMs, beside the runner's kernel. The matrix found that a read into an io_uring registered buffer never completes on 6.6.0 (and 6.5.0): registered buffers were dropped (D-107); the direct descriptor stays.
- [x] Performance gates on the hardware available, labelled Unverified (D-066): `harness gates` in CI on a memory-backed device (the gate of record), on WSL2 and on the Windows dev box; relative to the raw primitive and fio, same box and flags. On CI every gate passes or is reported, except G1, which is NOT RESOLVABLE: the VM's rounds drift by +-5 us against a +2 us gate, while store-io's own cost is 0.1-0.35 us per write (`harness/src/workloads/gates_g1.rs`; bare metal in `dev/TODO.md`). Power-safe and bare-metal gates are tracked in `dev/TODO.md`.
- [x] The v0.3 gates moved here (recorded 2026-10-12):
  - Linux barrier within + 2 us of the raw primitive: met (G2 in CI: p50 34.7 against 33.5 us, p99 46.7 against 45.0 us; measured in two consecutive windows, to be re-measured alternated as G1 is, `dev/TODO.md`);
  - N x `append` + one `sync_through` on Windows at least 20% better than fsys, or at the device floor: met (G13b, the dev box: 12 of 12 points at the floor; a later noisy run's one exception measured at the floor when rerun);
  - Linux page batches at least 20% better than fsys, or at the device floor: met in CI, on memory-backed devices only (G13a: 7 of 8 at least 20% better and 1 at the floor on a loop device over tmpfs in 0.4; 8 of 8 on null_blk since, but for two runs that missed one point each and passed when rerun). The floor there is raw writes one at a time, which a batch beats easily. **Open:** large batches on other devices. On a loop device over tmpfs, 256 pages reached 0.91x to 1.52x fsys's pages/s, by processor (2026-12-30, `dev/TODO.md`), and no real drive has been measured on bare metal;
  - Windows concurrent writers at 1, 2 and 4 at least 20% better than fsys, or at the device floor: met (G13c, the dev box: 1 better, 5 at the floor).

---

## v0.5 &mdash; macOS and the single-file container

macOS backend (`F_FULLFSYNC` for every flush; never classed power-safe); container format 2 (a paged region table, 65,536 regions by default; regions that grow in place, fixed size by default, or reserved and capped with `max_size`; any freed space reused; a damaged region made unavailable without closing the store); format-1 stores read-only, with a copy tool; one portable format on every system; unprivileged mode as a tested guarantee.

Exit criteria (dispositions recorded 2026-11-09, at the v0.5.0 release; the performance gates in CI's memory-backed device all pass, G1 included: 0.46 us over the raw primitive in 20 alternated rounds, none over the gate. Deferred to 0.6 or 0.7: the check of a store on a Mac's own drive on real hardware, D-134; CI's macOS runners are virtual machines, and the class of such a store stays "meant to be flush-required, not yet confirmed"):
- [x] Conformance on APFS (CI runner), NTFS and ext4. (APFS: the macOS backend, M2-M4; every CI run on macOS stable and 1.85.)
- [x] Containers made by the same operations on Linux, Windows and macOS identical in structure and data (field by field and byte for byte, except the fields that differ between any two creates: ids, times, fill keys), and each opens on every system. (`tests/portable.rs`, on every CI system: the masked container hashes the same, and a container made on Linux opens, reads and writes on all three.)
- [x] Zero idle wakeups. (`tests/idle.rs` in CI on every system: Linux on both tiers, macOS and Windows; 60 s with no thread of the store switched in or on a CPU.)
- [x] Every new integrity guard has a mutation entry; the simulator enumerates every crash point of every format-2 change. (An audit of every format-2 guard and change, 2026-10-26: 50 entries added, layered guards as joint entries, unreachable backstops and invariants listed in `dev/tools/mutate.py` with why; ten more crash enumerations. Fates past ten cached writes are sampled; two threads' interleavings are not enumerated, their commits are, one after the other.)

---

## v0.6 &mdash; Multi-device, NUMA, QoS

Mirror writes, dependent writes, multi-device barriers, flush-sharing certification, I/O classes, auto-tuned background budget, clone and unshare, many-file mode, streaming copy, prefetch.

**0.6.0 released 2026-11-20** (`docs/release/v0.6.0.md`): device and file identity; `StoreSet` with its barrier, dependent writes and ditto writes; I/O classes and per-device pacing with opt-in auto-tuning; read streams and prefetch; export to a caller's sink, to files (`FileSink`, `FileSource`) or straight into a new store (`StoreSink`), and import. G17, G18, G19 and G20 are gated in CI; G21 (export against fio) is published, not gated.

**0.6.1 released 2026-12-04** (`docs/release/v0.6.1.md`): the export's speed: its reads and writes overlapping on worker threads, zero-copy and batched-sync `FileSink` writes, `StoreSink`'s writes in flight together; G21 gated at 80%. Also cheaper durable writes on an inline platform and a 512-bit CRC-32C fold.

**0.6.2 released 2026-12-12** (`docs/release/v0.6.2.md`): range clone and unshare: a store knows when its container shares blocks with another file and caps its class at `FlushRequired` while it does (XFS), `Store::unshare` ends the sharing, and `copy_store_shared` copies a closed store by sharing its blocks where the file system can (XFS with reflink, btrfs). ReFS block cloning moves to 0.8 (D-199).

**0.6.3 released 2026-12-25** (`docs/release/v0.6.3.md`): copy-and-swap: `copy_store` leaves a source stamp beside its copy, and `swap_into` (`store-io swap`) puts the copy in its source's place in one rename, only if neither store changed since the copy, and finishes after a crash when run again. `Platform::rename_across`.

**0.6.4 released 2026-12-25** (`docs/release/v0.6.4.md`): write combining: `AppendRegion::combining()` packs small records from many callers into one write of whole blocks, each with its own ticket or receipt.

**0.6.5 released 2026-12-25** (`docs/release/v0.6.5.md`): shadow paging: regions of logical pages (kind 4) changed only by transactions, each commit a new version, every page read checked against its CRC, and a rollback reported and refused until accepted.

**0.6.6 released 2026-12-26** (`docs/release/v0.6.6.md`): many-file directory mode: `Directory::replace_batch` replaces many files with one directory flush, each whole after a crash, and `read` keeps up to `open_budget` files open.

**0.6.7 released 2026-12-26** (`docs/release/v0.6.7.md`): NUMA placement of a store's pool and flush thread on its device's node, asked for with `HostOptions`, never failing an open, and a `Registrar` told of every arena the store maps.

**0.6.8 released 2026-12-26** (`docs/release/v0.6.8.md`): files being deleted on Windows: a replace over such a name is refused cleanly and can be retried, where it poisoned the handle; flush sharing measured per file system on CI (ext4, XFS); the 0.6 docs completed.

The 0.6.x releases, in order: the export's speed, with G21 gated at 80% (0.6.1); range clone and unshare (0.6.2); copy-and-swap (0.6.3); write-combining append regions (0.6.4); shadow paging (0.6.5); many-file mode (0.6.6); NUMA and the registration hook (0.6.7); flush-sharing conformance per file system, and the exit gate (0.6.8).

Exit criteria:
- [x] At least 90% of summed per-device fio on the devices available (G17, CI's multi-device job).
- [x] Commit-class p99 at most 2x idle p99 under background load (G19, CI's calibrated device).
- [x] Flush-sharing conformance per filesystem and kernel (`docs/PLATFORMS.md`: ext4 and XFS on CI's kernel; the others are listed there as not measured).

---

## v0.7 &mdash; Alpha

No new features. The documentation brought up to date, the code cleaned and polished, performance tuned, and everything tested hard. From 0.7 the library is meant to be stable apart from what 0.8 and 0.9 add.

**0.7.0 released 2026-12-26** (`docs/release/v0.7.0.md`): the API settled for 1.0. Options, reports and enums can grow, `docs/API.md` section 20 says what the promise will cover, and `dev/api.txt` lists it, checked in CI.

**0.7.1 released 2026-12-27** (`docs/release/v0.7.1.md`): a file another program holds on Windows no longer stops a `Directory`, and closed files are let go.

Exit criteria:
- [x] Every document matches the code it describes. (Each of the five read against the code; every example in the guide and the README compiled by the tests.)
- [ ] Every performance gate green on CI and the dev box, with the margins published. (CI: green. The dev box, Windows on NTFS: G21, an export to `FileSink`, fails at about 8% of fio's lower side against 80%, its 34 regions a file each; one region to one file reached 57% in the median of 10 rounds on 2026-12-27, and one new file written from memory 96%. NTFS performs a new file's writes one at a time, but writing several files at once was measured too and not kept: 0.8 below. G13b, N appends and one flush against fsys, is measured in 20 alternated rounds a point since 2026-12-29, the target unchanged, and passed twice: 12 of 12 points at the device floor, store-io / raw medians 0.94 to 1.02. Open until G21 is met.)
- [x] Fuzz campaigns run on every decoder. (14 targets, 2 h each on Linux, about 16.5 billion runs, 2026-12-26: no crash, hang or memory limit reached.)

---

## v0.8 &mdash; Raw namespace and NVMe passthrough

`uring_cmd`, IOPOLL with a second ring, privilege reporting. Needs a bare-metal Linux test machine with an NVMe drive that supports namespace management.

Also ReFS block cloning on Windows (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`: Windows `clone_range`, its sharing read and unshare), moved here from 0.6.2.

**0.8.0 released 2026-12-27** (`docs/release/v0.8.0.md`): a call that says whether a copy is complete (`check_copy`, `store-io check`), and a refusal of its own for a file Windows denies access to. Passthrough and ReFS cloning follow in a later release.

**0.8.1 released 2026-12-27** (`docs/release/v0.8.1.md`): on Windows, a `remove` that meets the end of another remove of the same file answers `NotFound`, where 0.8.0 could answer `AccessDenied`.

Not kept: an export written to several files at once. Built and measured on NTFS (2026-12-27, a consumer NVMe drive, 10 alternated rounds of 256 MiB): over two files it moved 1.20 times what one file does (the median of the rounds' ratios, 0.31 to 1.71), over 4, 8 and 16 files less. That is too little for a second backup format. The export's own way from read to write is the next place to look.

Exit criteria:
- [ ] Same conformance suite.
- [ ] Passthrough performance published.

---

## v0.9 &mdash; Certification

Everything in [`dev/TODO.md`](./TODO.md) that needs hardware: power-cut rig (the test machine, a relay cutting the drive's own power, a second machine as controller; at least 500 cycles per device class, 3,000 per certified model and firmware), power-safe reference measurements, bare-metal Linux kernel matrix, macOS measurements per model.

**0.9.0 released 2026-12-30** (`docs/release/v0.9.0.md`): the last breaking changes planned before 1.0, only store-io's own list makes a receipt `Certified` (empty until a drive has passed), `AppendRegion::recover`, a replace cut short on Windows finished, and the crash replay on NTFS. No drive's power has been cut yet: that, and the criteria below, remain.

**0.9.1** (`docs/release/v0.9.1.md`): on Windows a folder is worked through its own handle, so a path redirected meanwhile changes nothing.

**0.9.2** (`docs/release/v0.9.2.md`): on Windows every disk under a volume is asked, and the weakest decides.

**0.9.3** (`docs/release/v0.9.3.md`): a `PowerSafe` store asks its drives' health while it is open, and stops writing when the power-loss backup has failed.

**0.9.4** (`docs/release/v0.9.4.md`): no new store in a folder that a cloud program syncs (Windows), and every drive under a store is asked for its health for itself.

**0.9.5** (`docs/release/v0.9.5.md`): the report as JSON, and a drive that never answers keeps one thread in the whole process.

**0.9.6** (`docs/release/v0.9.6.md`): a refusal over one option names it.

Exit criteria:
- [ ] Rig logs published with the release.
- [ ] The power-safe gates measured on a power-loss-protected drive.

---

## 1.0 &mdash; Stable API and format

The SemVer promise starts here: the API and the container format are stable, proven on CI's Linux kernel matrix, Windows and macOS runners, WSL, the dev box, the bare-metal test machine and the power-cut rig. Final polish, performance work and testing; SemVer and MSRV policy; supply-chain checks.

Exit criteria:
- [ ] Every MUST requirement green.
- [ ] The durability documentation names what is proven, with the rig's evidence.

**Changed 2026-11-19 (D-167):** certification, the power-safe reference measurements and the bare-metal matrix move from 1.x to 0.9, before the freeze, so nothing planned for 1.0 is left for after it. (Earlier, D-120 had moved them to 1.x.)

---

## Performance gates (per device class)

Every gate is relative to fio on the same box, kernel, filesystem and flags. Every result names the device, durability class, filesystem, OS and kernel, and fsync status.

| Metric | Power-safe device | Flush-required device |
|---|---|---|
| QD1 4 KiB durable write | p50 within fio + 2 us, p99 within fio + 5 us | within fio with the same primitive + 2 us (Linux) or + 3% (Windows, macOS) |
| Barrier, one writer | completion tracking, 0 syscalls, at most 1 us over completion | raw primitive + 2 us p50 / + 5 us p99 (Linux); + 3% (Windows, macOS); never a timer quantum |
| QD1 durable writes/s | at least 90% of fio | at least 90% of fio write+fdatasync |
| 4 KiB durable random write, QD 32+ | at least 90% of fio per device | syncs/s reported at QD 1, 4 and 16 against fio |
| Per-core submit efficiency | at least 90% of `t/io_uring` IOPS per core on null_blk | same |
| Sequential write, 128 KiB+ | at least 90% of fio | same |
| Scan | at least 85% of fio sequential read | same |
| Hot path | 0 allocations after init, no lock or futex in submit/reap, no timed waits | same |
| Idle, 60 s | 0 syscalls, 0 I/Os, 0 timer wakeups | same |
| QoS | commit-class p99 at most 2x idle p99 under background load | same |
| Observer | compiled out when off; at most 20 ns/op and 5% IOPS when on | same |
| Multi-device | at least 90% of summed per-device fio, up to 4 devices | same |
| Against fsys | at least 20% faster per comparable operation, or proven at the device floor | same |
| Lone writer | one durable write costs one primitive, never waits for company | same |
| Concurrent writers | durable ops/s rises with writer count through flush sharing (no window, no timer) | same |
| Caller batch | N writes + one barrier costs N writes + one primitive | same |
