# store-io &mdash; Later List

> Work that is parked, not dropped. Nothing here blocks a usable store-io release or the 1.0 API and format freeze; the hardware items are 0.9's certification (ROADMAP). Each item says what it unlocks. Tick it when done and note the date.

---

## Hardware we do not have yet

A local test box is approved (2026-10-20), not yet bought: a bare-metal Linux machine (8+ cores, 64 GB ECC, PCIe 4.0) with a consumer NVMe boot drive and a separate power-loss-protected NVMe, "power on after AC loss" in its firmware, a smart plug that cuts its power, and the maintainer's workstation as the power-cut controller. When it arrives it covers the first three items below.

- [ ] **Power-loss-protected enterprise NVMe** (for example a used Samsung PM9A3). Unlocks: the power-safe performance gates (durable write in ~6-12 us) and every "power-safe" measurement.
- [ ] **Bare-metal Linux box** (the test box). Unlocks: real Linux latency numbers, kernel-version matrix (5.15, 6.1, 6.6, 6.12, mainline), `blktrace`/`nvme` traces, null_blk CPU ceilings.
- [ ] **Power-cut rig** (the test box, a relay cutting the drive's own power, a small second machine logging acknowledgements over the network and checking them after each cut; a smart plug on the box as an extra test, which gives no certificate). Unlocks: proof that acknowledged writes survive real power loss, 500 / 3,000-cycle certification, and certifying (or ruling out) the fast write-through path on Windows (Windows on a second partition of the test box's boot drive).
- [ ] **Mac measurements** (the maintainer's MacBook, when offered; an external Thunderbolt NVMe if possible). Unlocks: macOS flush costs per model, beyond the CI runners.

## API additions

- [x] **A call that says "this target is a complete copy of that source"** (0.8; `verify_copy` and `store-io verify` since 0.9): `check_copy` and `store-io check`: read-only on both stores, every region compared byte for byte, shadow regions included, and the copy's name made durable; what it cannot show is listed beside its answer (`docs/GUIDE.md`, section 14).

## Later opt-ins (need approval when designed)

- [ ] **Evidence attestation for unprivileged stores** (1.x, D-120): a one-time privileged `store-io probe --attest` records the device evidence (SMART capacitor health, identify data) in a root-owned file; an unprivileged store verifies it at open (device identity, age limit) and may then be classed power-safe. Unlocks: the power-safe fast path without the database holding disk privileges.

## Measurements waiting on that hardware

- [ ] Linux: FUA write vs write + flush, per kernel and filesystem (needs bare metal + PLP drive).
- [ ] Linux: raw block device flush counts and latency (bare metal).
- [ ] Linux: flush sharing between concurrent writers (bare metal). On CI's virtual machines (2026-11-02, D-139), eight writers over null_blk match eight writers each flushing its own; measure the same on bare metal with `harness/examples/g15probe.rs`.
- [ ] Linux: lock release vs a crashed owner's in-flight writes, across kernels (bare metal or VMs).
- [ ] Linux: io_uring wake-up and reap costs; null_blk per-core ceilings (bare metal).
- [ ] Linux: G1 (QD1 4 KiB durable write p50 within the raw primitive + 2 us) on bare metal. On CI's VM it is NOT RESOLVABLE: 20 alternated rounds drift +-5 us against each other. store-io's own cost is 0.1-0.35 us per write (simulator; CI A/B against the raw call on the store's own container, 2026-10-19).
- [ ] Probe golden captures from real drives (bare metal + PLP drive).
- [ ] NUMA placement (V12, PLANNING R5.11) on a two-node machine (a rented two-socket instance): `/proc/self/numa_maps` or `move_pages` showing a placed store's pool pages on the device's node after first touch, the flush thread's CPUs, and the commit latency with and without `NumaPolicy::DeviceNode`. Tested so far only as a no-op on one node (E7).
- [ ] macOS: flush costs per model, directory flush support (Mac).
- [ ] Windows: does a flush stall writes in the driver or the drive? (ETW timeline; can run on the dev box later).
- [x] (2026-10-29, `crates/store-io-win/tests/kill.rs`) Windows: kill a process with writes in flight and prove the ownership lock is not released until they have landed (can run on the dev box). Until it passes, fencing on Windows rests on the lock alone and is not certified. (Now: no late write in 250 rounds at 512 MiB in flight on the dev box, NTFS; the test runs once per CI run on Windows' runner.)

## Settings changes James runs and reverts

- [ ] Turn this drive's write cache **off** for one test, then back on (tells us whether the 55 us write-through result is real or the drive ignoring it).
- [ ] Turn the NVMe idle power timeout **off** for one test, then back on (removes wake-up delay from flush measurements).

## Our own replacements for third-party crates

- [ ] **Error-derive crate** (our own `thiserror`): a small macro that writes `Display` and `Error` impls for error enums. store-io hand-writes these impls for now.
- [ ] **Secure-wipe crate** (our own `zeroize`): wipe secret bytes so the compiler cannot skip the wipe (volatile writes + a compiler fence). store-io carries a small internal version for now.

## Found in review (2026-10-12), not yet fixed

- [x] (2026-10-20, v0.5) `errno::is_media_error` matches Linux errno numbers only (61, 74 and 117 mean other things on macOS). Harmless while the posix backend is Linux-only; make it per-OS like `is_unsupported` before the macOS backend (v0.5).
- [x] (2026-10-24, v0.5 E6: `Store::repair_unavailable`, the v0.5 brief's Q6, approved in D-108) A region found unavailable (for example cut off by a short container) has no handle, so it can never be released, and while a truncated one exists the store refuses all growth. The store stays safe but cannot provision again. An explicit, logged repair operation needs a design and James's approval.
- [x] (2026-10-28, v0.5: format 2 in tests/format2_regions.rs and format2_release.rs; format 1 in tests/format1.rs) The `HeaderInvalid`, `HeaderMismatch` and `HeaderReleased` reasons are tested only through their error mapping, never by damaging a real store.

## Supply chain

- [ ] Own `cargo vet` audit of `libc` (a delta from the newest version an imported audit set covers). Until then it is exempted in `supply-chain/config.toml`; `windows-sys` is trusted through its publisher, and only `loom`'s test-only tree is exempted besides.

## Design gaps carried into the architecture phase

- [ ] Streaming copy for backup and replication (sink protocol, bounded memory).
- [x] Finding the exact bad sector when a read fails: scans and reads bisect a failing read down to one logical block (sector) where the probe reports it, else one store block.
- [ ] Keeping commit writes fast while background writes run (store-io's own pacing).

## Found while documenting (2026-10-09), not yet fixed

- [x] (2026-10-28, v0.5) Windows probe: a Storage Spaces disk reports a virtual bus and is classed `Unverified` with the reason `Hypervisor`; it should be a storage-stack layer with its own reason. (Now `StackLayer::Pool`, reason `StoragePool`.)
- [x] (2026-10-28, v0.5) Linux probe: NVMe over fabrics transports are reported as a local NVMe bus. (Now `Bus::Remote`, reason `RemoteTarget`, also for iSCSI and Fibre Channel on Linux and Windows; every controller of a multipath subsystem counted.)
- [x] (2026-10-28, v0.5) Windows probe: Identify Namespace always asks for namespace 1. (Its answer is now used only when the namespace is the disk's size; two namespaces of one size still cannot be told apart.)
- [x] (2026-12-25, 0.7: removed) Defined but never produced: `Error::Fenced` (D-049 makes fencing the OS lock and the acquire barrier, so nothing could raise it). Reserved and documented as such: `Reason::KnownBug` (no rule yet), `StackLayer::Filter` (no backend detects one), `DurableReceipt::untorn()` (false until untorn writes are certified). (`StackLayer::VirtualDisk` is produced, for a macOS disk image.)
- [x] (2026-10-28, v0.5: format 2 checks every region header against its table entry, `check_region` and `Entry2::check_header`; the gap and chain-break flags never change a winner and format 2 does not act on them by its spec, FORMAT.md Part I; format 1 opens read-only, its map from the entry) Open is lenient where it could be strict: a region header's data offset and size are not compared with its table entry; unconfirmed winners and the generation-gap and chain-break flags are accepted silently. (Fixed 2026-10-12: a non-zero volume `features` value or a longer record is refused as `Unsupported`, and the volume record's reserved bytes must be zero.)
- [x] (2026-10-28, v0.5: fixed by the 0.5 audit, `errno::is_lock_held` at every lock; tested with the simulator's `fail_lock` at create, open, read-only open, copy and directory changes) Every lock failure is reported as `Locked`, even when the cause is another error.
- [x] (v0.5: format 2 removes a released region's entry from its page, and its footprint is free space reused by any placement it fits, FORMAT.md sections 8 and 17; format 1, which kept released entries, is read-only from 0.5) Released table entries are reused only by a region of exactly the same size: a store that releases many differently sized regions can fill its region table with released entries (`NoSpace(Table)`). Needs merging or compaction of released entries.
- [x] (2026-10-28, v0.5: tests/format2_regions.rs, a region header pair through every call, and a table page or volume record opening read-only) A test that a pair carrying an unknown read-only-compatible flag is never overwritten (needs a slot writer that can set flags).

## Found in v0.4 (2026-10-19), not yet done

- [x] (2026-10-28, v0.5: both formats report success unless the store is poisoned) A release whose table update is durable but whose header rewrite then fails (pool exhausted, a lane that cannot be cleared) returns an error for a release that is committed (since 0.3.0). Report it as done with the header write's failure noted, or retry the header write.
- [x] (2026-10-28, v0.5: the visitor never runs with a shared lane held; an append waiting for room also no longer holds one) A scan visitor that provisions holds a shared lane while it waits for the metadata lock; with every shared lane so held (one is enough with `queues: 1`), provisioning and release, which need a lane under the lock, wait forever (since the visitor-provisioning case existed). Give metadata changes a lane of their own, as the flush leader has.

- [x] (2026-10-20, v0.5) Harness: G2 (barrier p50 + 2 us, p99 + 5 us) compares two consecutive W1 windows, the drift G1 was moved off (gates_g1.rs); give it the same alternation.
- [x] (2026-10-20, v0.5: `append_window`, in bytes) `StoreOptions::append_ring` is counted in blocks, so its default (4096) holds only 2 MiB ahead at 512-byte blocks: a `Submitter` appending 1 MiB eight deep there gets `TooManyInFlight` (G6 raises it). A ring sized in bytes, or a default scaled by the block size.
- [ ] Registered io_uring buffers were dropped (D-107: `READ_FIXED` never completes on Linux 6.5.0 and 6.6.0, and no probe tells kernels apart). Bringing them back needs a safe way to tell a fixed kernel from a broken one and a measured gain; a new roadmap item for the maintainer.
- [ ] Windows: `test_a_replace_racing_a_remove_ends_in_one_order_or_is_refused` (`tests/native.rs`) failed once on the dev box (2026-12-26): the replace returned an error other than `NameBusy`, and its text was not kept. A rename against a delete alone gives one error only, `STATUS_DELETE_PENDING` (62,303 raw rounds, 195 collisions, Windows 11 10.0.26300). A third program holding the file open without sharing deletes gives `ERROR_SHARING_VIOLATION`, names unchanged, which was reported as `DurabilityUnknown`: fixed (`NameBusy`), and the likely cause, not proved. Close it if the test stays quiet through 0.8.
- [x] (2026-12-27, v0.8: `NotWritten(AccessDenied)`, for a refused remove and swap too, on local NTFS and ReFS volumes; a FAT volume's refusal over an open target stays unknown) Windows: a `Directory::replace` over a read-only file is refused by Windows with nothing changed (`STATUS_ACCESS_DENIED`) and still reported as `DurabilityUnknown`, poisoning the handle. It would need a cause of its own: trying again does not help.
- [x] (2026-12-30, v0.9.1: both through the handle; the two untested points at the end have an entry of their own below) Windows: `Platform::refused_unchanged` asks the directory's handle, while renames and removes go by path text: a junction or `subst` drive on the way, pointed elsewhere while the `Directory` is open, could get its answer from another volume. Changes relative to the directory's handle (`RootDirectory`) would close it. Also untested: the ReFS answer (`FSCTL_GET_REFS_VOLUME_DATA` on a directory handle), and which directory `swap_into` asks about (the simulator ignores it).
- [ ] Windows, untested: which directory `swap_into` asks about (the simulator ignores it).
- [ ] Windows: a copy, an import and an export into a new store look the target's path up twice (`TargetDir::open`, then the new store). Redirected in between, the call fails, and `store.sio.copying` can stay in the other folder and the source stamp in the first. Look it up once.
- [ ] Windows, ReFS and exFAT: a `Directory::read` racing a `remove` of the same file can fail `Io(Read)` with error 2 instead of `NotFound` (seen in CI on Windows Server 2022 and 2025; the same before 0.9.1). `test_a_cached_read_racing_a_remove_returns_the_file_whole_or_not_found` accepts it there. The cause: a queue opens the file again (`ReOpenFile`), which these file systems refuse once the file is deleted. On ReFS of Server 2025 a file replaced by a rename is refused so too (a conformance scenario).
- [ ] Windows: a new directory on a share that can flush directories but gives no file ids (id 0 for every file): the call fails and the empty directory stays, since both the check of the path and the removal go by the id. A second attempt finds it and opens it. No such share is known; found by reading, not seen.
- [ ] The tests that write 4 KiB pages through the native backend fail with `NotWritten(Misaligned)` on a device that asks for larger blocks (a CI machine with Windows Server 2022 reported 8192 on 2026-12-30). The refusal is right; let the tests ask for the block size.
- [ ] Windows, G21: find where an export's time goes. Measured 2026-12-27 on the dev box (NTFS, a consumer NVMe drive, Windows 11, desktop programs open, no builds running; 10 rounds in alternating order, 256 MiB a shape), medians in MB/s (lowest to highest): an export of one region to one file 962 (276 to 1,160); one new file written from memory, allocated first, 1,592 (308 to 1,960); fio reading one file and writing another, its slower side, 1,632 (976 to 2,013). **Profiled 2026-12-27** (the same drive, slower that hour; 10 rounds of 256 MiB): 67 to 83% of an export to a file passes inside `WriteFile`, which on NTFS returns for a new file only when the drive has the data, though the handle is an overlapped one; checksums and copying 5 to 9%, `ReadFile` 3 to 4%, waiting for reads 0.5 to 5%. So one write goes at a time. Raising the valid data length first would end it, but needs a privilege that shows old disk contents to the caller; store-io does not ask for it.
- [x] (2026-12-27: measured, not kept) Windows: an export striped over several files. The rule, set before the run: 1.5 times the export to one file, in the median of the rounds' ratios, or it does not ship; plain copies had to reach 1.5 too. In the run above: 2 files 1.20 (0.31 to 1.71), 4 files 1.17 (0.30 to 3.53), 8 files 1.02 (0.29 to 2.88), 16 files 0.94 (0.29 to 3.62); plain copies 1.56, 1.62 and 1.58 over 2, 4 and 8 files. The drive fell to about 300 MB/s in some rounds, whatever the shape. One consumer drive only: a server with several NVMe drives may differ, which would be a reason to measure there first.
- [ ] Windows: the gates on the dev box are noise-bound (a consumer NVMe whose flush swings 1-4 ms); G2, G6 and one G13b point failed in one run (the G13b point measured at the device floor, three times, when rerun alone; the earlier full run passed G13b 12 of 12). A quieter Windows box (or ETW-timed runs) for a Windows gate of record. (2026-12-26: G13b passed on d87bb9f and failed on 98c59af and bff15a5, with no change to appends between. Paired, 30 alternated rounds a point: store-io / raw medians 0.84 to 1.21 over all 12 points, but for one of 0.68 at 1000 x 4 KiB, which repeated at 0.84, 1.06 and 1.08; raw / raw 0.84 to 1.15. Since 2026-12-29 G13b is judged on the median of 20 alternated rounds, the target unchanged: 12 of 12 points at the floor in both runs, medians 0.94 to 1.02, raw / raw 0.96 to 1.06.)
- [ ] Xeon 6 runners (about 1 in 15 of CI's, where a durable write takes 4-5 µs): G3 against raw sits at 0.90-0.92 and G6 at 0.93-1.02, so both can fail on a noisy runner. G3 failed once in 120 runners (D-140, 0.878x) while G1, alternated on the same machine, read 0.34 µs over a 4.4 µs raw, in the gate. G3 now compares alternated runs (D-141): its noise is gone, but on the 6975P-C store-io is 0.902-0.904x of raw (0.39 µs over a 3.5 µs write), so G3 there is a cost to cut, not noise.
- [ ] G13a missed once in 52 CI runs (52060916001, attempt 1, AMD EPYC 9V45, 2026-12-27): the p99 of 64 random pages and a barrier 1.13x fsys's, gate 1.2x; the rerun and eight earlier runs on that model passed 8 of 8. A second miss would call for alternated rounds, as G1 has, not a lower gate.

## Performance follow-ups from the harness (2026-10-09)

- [ ] Unbatched small appends: N × `append` + one `sync_through` writes one block-padded write per append (2-9% of fsys on 64-byte records, where fsys buffers appends in memory). `AppendBatch` is the fast path (1.4-4x fsys); the engine layer (0.4) should also let appends be submitted without waiting for each completion. (2026-10-29: the `Submitter` (0.4) submits appends without waiting. N × `append` is at the floor of its design, 0.88x raw padded writes at 1000 × 64 B on WSL (2026-10-14), still 0.04x fsys: D-046 never rewrites a written block, so each append is its own block. Closing the gap needs write-combining of appends not yet synced (packed positions, reads of the combined tail, what a crash loses): a design for the v0.6 plan, not a defect.)
- [x] (v0.4: io_uring by default and the bounded submit pool; WSL 2026-10-14, io_uring: 256-page batches 1.95x fsys and 6.7x raw, 8 MiB reads 0.74x raw; CI G13a 8 of 8 at least 20% better than fsys) Linux synchronous tier runs batches and large reads one operation at a time (page batches 0.13x fsys at 256 pages on WSL, 8 MiB reads 0.37x raw). Needs io_uring (0.4) or a bounded submit pool / vectored transfers.
- [x] (v0.4: `scan` lends the pooled buffers and a `Submitter`'s reads fill a buffer from `take_buf`, no copy: CI G7 scan 7686 MB/s against fio's 7804, 2026-10-29) Region reads copy from the pooled buffer into the caller's (the remaining 1 MiB read gap, about 20%). Lending pooled buffers (engine layer) removes it. The blocking `read(&mut [u8])` still copies, by design: direct I/O needs aligned memory, and a read whose wait fails stays in flight, so it never targets the caller's memory (documented on both `read`s; CI 2026-10-29: 1 MiB 6677 and 8 MiB 5910 MB/s, against fio's 8209 at QD1 and 7804 at QD8 (1 MiB requests), on a memory-backed device, where the device is itself a copy).
- [x] (2026-10-29: `--settle`, 10 s idle before each workload by default, recorded in the report) Harness: store-io variants always run first in a workload, so they pay for a consumer SSD's recovery after the previous workload's writes (one run measured `append_durable` at 0.12x raw, the same calls split in two at 0.8x moments later). Interleave the systems or idle between workloads.
