<h1 align="center">
    <img width="90px" height="auto" src="https://raw.githubusercontent.com/jamesgober/jamesgober/main/media/icons/hexagon-3.svg" alt="Triple Hexagon">
    <br><b>CHANGELOG</b>
</h1>
<p>
  All notable changes to <code>store-io</code> will be documented in this file. The format is based on <a href="https://keepachangelog.com/en/1.1.0/">Keep a Changelog</a>,
  and this project adheres to <a href="https://semver.org/spec/v2.0.0.html/">Semantic Versioning</a>.
</p>

---

## [Unreleased]

### Added

- `ErrorContext::option` (`RefusedOption`): `NotWritten(InvalidOptions)` over
  one option names it, with the number given and what is allowed, and so does
  the error's text. It said only that the options contradict each other.
  For the pacing options of `StoreOptions`, `StreamOptions` (`depth`,
  `lend`), `DirectoryOptions::open_budget`, `RegionOptions::max_size` and
  `ShadowOptions` (`pages`, `page_size`).

### Changed

- **An option outside its range is refused** (`NotWritten(InvalidOptions)`,
  the option named), where the nearest value inside was used: `max_io`,
  `max_write`, `log2_table_slot` (by what makes a store), `buffers_per_class`,
  `queue_depth`, `flushes_in_flight` and `SubmitterConfig::depth`. The printed
  report names those your program gives since 0.9.4.
- `buffers_per_class` and `large_buffers` above 16,777,215 are
  `NotWritten(InvalidOptions)`; they were `NotWritten(PoolExhausted)`.
- An import, a `StoreSink`, a `FileSink` and a `FileSource` refuse the store
  options `create` and `open` refuse, the pacing options among them.

### Removed

- `StoreReport::adjusted` and `AdjustedOption`, deprecated since 0.9.5.
- What is deprecated since 0.9.4: `NotWrittenCause::OverwritesDurable`,
  `CorruptionKind::IdentityMismatch`, `Capability::TrimInPlace`,
  `Capability::AtomicWrite` and `Reason::KnownBug`, which nothing returned,
  and `io_uring_fallbacks()` (`Store::io_path().fallbacks` says it on every
  system).

## [0.9.5] - 2027-01-01

### Added

- `StoreReport::to_json` and `Probe::to_json`: the report as JSON text, for a
  program to store and read, and `store-io probe --json` and
  `store-io info --json`. Its keys and words are listed in the API reference
  and are only ever added to. Serial numbers, paths and region names are left
  out unless asked for (`to_json_with_names`, `--names`), and so is a model or
  firmware text that holds a serial number store-io has read. The store's
  random id is always in it.
- `HealthReader::drive`, for implementers of `Platform`: which drive a reader
  asks. `None` by default: nothing changes for a backend without it.

### Fixed

- A drive that never answers when it is asked for its health keeps one thread
  in the whole process. A program that opened and closed a store on it again
  and again gathered one for each open. Stores on one drive now have one look
  at it between them, and what it finds counts for each. Not where the system
  cannot tell the drive apart from the next one in its place: Linux before
  5.15, and a disk on Windows that reports no serial number. There the
  threads still gather. A drive's silence is shared as well: a store that
  needs a fresh answer waits for a look that is already out, and so for a
  request that was lost, until the system gives it up.

- `docs/FORMAT.md`: which lists of an open's report are cut at 256 items and
  which never are, the order of the checks before a writable open reads, and
  what a clean close is for a slot region's possibly lost header write.

### Deprecated

These go in 1.0.

- `StoreReport::adjusted` and `AdjustedOption`. Until 1.0 the printed report
  names each option used otherwise than given. From 1.0 on `create` and `open`
  refuse such a value and the error names the option. The JSON report has
  no such key, for its keys stay.

## [0.9.4] - 2026-12-31

### Added

- `Trust::synced_folders` (`SyncedFolders`): what is allowed in a folder
  that a cloud program syncs. `NoNewStore` is the default, `Refuse` also
  opens nothing there for writing and swaps no copy in, `Allow` makes new
  stores.
- `StoreReport::adjusted` (`AdjustedOption`): the `StoreOptions` given with a
  value outside their range, for which the store has always used the nearest
  one inside without a word: `max_io`, `max_write`, `log2_table_slot`,
  `buffers_per_class`, `queue_depth`, `flushes_in_flight`. The report prints
  them. `Submitter::depth()` tells a submitter's. **From 1.0 on such a value
  is refused.**
- `name()` and `id()` on `AppendRegion`, `PageRegion` and `Slot`, and `id()`
  on `ShadowRegion`.
- `NotWrittenCause::NotOffered`: Windows, a local volume whose file system
  says that it does not offer renames. A `Directory` change there was
  `DurabilityUnknown` and poisoned the handle, though nothing had changed.
- `IoPath::fallbacks`, on every system.

### Deprecated

These go in 1.0.

- Names that nothing returns: `NotWrittenCause::OverwritesDurable`,
  `CorruptionKind::IdentityMismatch`, `Capability::TrimInPlace`,
  `Capability::AtomicWrite` and `Reason::KnownBug`.
- `io_uring_fallbacks()` (Linux): use `Store::io_path().fallbacks`.

### Changed

- **Windows: no new store is made in a folder that a cloud program syncs.**
  `create`, a copy, and an import or an export into a store fail there with
  the new cause `SyncedFolder`. No store is made; at most the folder and a
  `store.sio.copy-lock` stay. Where Windows gives no answer, the store
  is made. A store that is there already opens as before; its report and
  `store-io probe` print the reason as a `WARNING`. A folder counts only
  while a program has it registered with Windows, whatever its name.
- `store-io-platform` (**breaking** for outside implementers of `Platform`,
  no others): `Platform::health_reader` is now `health_readers`, one reader
  for each drive, and `HealthLook::of_all` and `HealthLook::join` are gone.

### Fixed

- A `PowerSafe` store on a volume of several drives asked them for their
  health one after the other, and none any more once one had failed. A drive
  that did not answer hid another's failure until the system gave the request
  up, and where a store goes on after one failure (with flushes), a second
  drive's was not learned before the next open. Each drive is now asked for
  itself.
- Windows: a copy, an import or an export into a new store looked its
  target's path up twice. A link in the path turned to another folder
  between the two made the call fail, and could leave `store.sio.copying` in
  the other folder. The path is now looked up once, and the store ends in the
  folder the call began in.
- An import, or an export into a store, that ran out of space left its
  unfinished store (`store.sio.copying`) there until the next one into that
  folder. It is removed at once, as a copy's is.

## [0.9.3] - 2026-12-31

### Added

- `Store::health()` and `Directory::health()` ask the drive for its health
  now and say what is known (`HealthReport`): whether its power-loss backup
  works, when it last said so, why it did not answer, and how far each
  append region was durable at the last good answer.
- Tests: files written by 0.4.1, 0.5.0, 0.6.8, 0.7.1 and 0.9.1 are kept in
  the repository (`tests/data/released/`). Every later version must open,
  read, copy and import them, and write to those of container format 2.
- Tests on more real conditions: ext4 and XFS without a free block, an
  exhausted thin pool, md arrays that lose a disk while a store writes,
  blocks that cannot be read, writes that fail while reads work; hosts that
  refuse io_uring (Docker's default filter, the kernel's own switch); and
  Linux 6.12, 6.18 and 7.4.

### Fixed

- Windows, ReFS and exFAT: a read that met a `remove` or `replace` of the
  same file, or began after it on a file opened before, could fail with `Io`
  and Windows error 2. It now gives the bytes of the file it opened, as on
  NTFS. The same goes for a reader of a store that `swap_into` replaced.
- A file system without room for even an empty file, as a full XFS is, gave
  `Io` (`Op::Create`) from `Directory::replace` and `replace_batch`, from
  creating a store, and from a copy, an export, an import, a swap or
  `probe`. Now it is `NoSpace`, as documented; so is an export into files
  that runs out of room after it began, and a swap or a copy that has no
  room for its small files. In each case nothing was lost and no handle
  poisoned, before and now.
- **A call could wait for ever after a shadow region's write failed.** In
  0.6.5 to 0.9.2 a durable append, a `sync_through` or an append without
  room that waited for an earlier write of a `Submitter` went on waiting
  when a shadow region's commit, release or accepted rollback failed
  meanwhile and stopped the store, until somebody took the `Submitter`'s
  completions. It now fails with `Poisoned`, as after any other failure.
- A copy refused because the drive is full left its temporary store there
  until the next copy into that directory. It is removed at once.

### Changed

- **Windows: the report names a folder that a cloud program syncs.** Such a
  program (OneDrive, for one) may take the store's file off the drive,
  replace it, or copy it half written: keep a store elsewhere. The report
  and `store-io probe` give the new reason `SyncedFolder`; the class stays
  what the drive gives, and nothing is refused. (0.9.4 will refuse to make a
  new store there; one that is there will still open.) Only programs that
  register the folder with Windows are found. The report has a new line,
  `sync program`, and `Evidence::fs` a new field, `sync`.
- **A store stops writing when the drive's power-loss backup fails while it
  is open.** This is about stores classed `PowerSafe`. Durable writes have
  the drive's health read again, at most every ten seconds, and do not wait
  for it; only the first after a pause of a minute does, and none of a
  `Submitter`'s. When the backup has failed, writes fail with an error that
  names the reason `BackupFailed` (`FirstCause::reason`, or the new
  `ErrorContext::reason()` where a commit was already written), and reads
  go on; with an attestation, or with refused drives allowed, the
  store goes on writing, with flushes. When the health cannot be read for a
  minute, writes are flushed and receipts say `FlushRequired` until it can.
  A process that opens a store as root on Linux and then gives up
  `CAP_SYS_ADMIN` gets that. Before, the health was read only at open
  (`docs/DURABILITY.md`, section 11, says what is still not covered).
- An import, or an export into a store, whose very last write fails (the
  record that the new store was closed cleanly) fails, and no store is put
  in place. Before, the store was put in place with all its data, but
  without that record.
- Windows: using a `Directory` whose own folder was made a junction or a
  mount point while it was open fails with one Windows error, 4395, on
  every file system. Before, the number was the file system's own (1921, 161
  or 4392).
- **A drive whose power-loss backup has failed is refused when a store is
  opened, on every system.** A drive that reports no volatile write cache
  may do nothing on a flush, so a flush does not make up for a failed
  backup. Before, Windows opened such a drive as `FlushRequired` and relied
  on its flushes, as did Linux where the kernel sends them. Now it is
  `Unverified` with the reason `BackupFailed` (`Unsafe` where the system
  sends no flush, as before): a store on it opens read-only, or for writing
  with an attestation or with refused drives allowed. A drive that reports a
  volatile cache is judged by its flushes, as before.
  `swap_into` and `verify_copy` ask the drive before their first change and
  refuse it in the same way; the new `SwapOptions::trust`, and the `trust`
  in `VerifyOptions::store`, allow it.

## [0.9.2] - 2026-12-30

### Fixed

- **Windows: a volume on several disks was judged by its first disk alone.**
  In 0.3.0 to 0.9.1 a store or a `Directory` on a spanned, striped or
  mirrored volume of dynamic disks took the flush support, the write cache,
  the bus and the health of the first disk for all of them. It was accepted
  though another disk drops flushes ("Turn off Windows write-cache buffer
  flushing"), where acknowledged writes can be lost in a power cut, or is of
  a kind store-io does not trust by itself; and it could be called
  `PowerSafe` though another disk has a volatile cache. Now every disk is
  asked and the weakest decides, so such a store can be refused for writing;
  a disk that cannot be asked leaves the volume `Unverified`. Volumes on one
  disk, RAID controllers' volumes and Storage Spaces are not concerned.
  Found by reading the code, not seen on a real volume.

## [0.9.1] - 2026-12-30

### Fixed

- **Windows: a receipt could be wrong when the path of an open folder was
  redirected.** In 0.3.0 to 0.9.0 a `Directory`, an export to files, the
  last steps of a store copy and `swap_into` looked each file up by the
  folder's path, but flushed the folder opened first. When a junction, a
  `subst` drive or a mount point on that path was pointed elsewhere
  meanwhile, a change went to the other folder, whose device had not been
  checked, and its receipt named the class of the first. It said durable
  for a change that nothing had flushed. Even a drive that store-io refuses
  when opened directly, such as an exFAT one, was written to in this way,
  with a receipt. Now every file is found, made, renamed and removed through
  the handle of the folder that was opened, as on Linux and macOS.
- Windows: a folder made by `Directory::open_with` or for a new store is
  made, opened and flushed through the handle of its parent. Before, each of
  the three looked the path up again, so with the path redirected in between
  another parent could be flushed than the one that has the new folder. A
  folder just made that cannot be opened again by its path (its rights
  refuse the one who made it) is removed again, if they may delete it;
  before, it was left behind.
- Windows: in some builds a `remove` failed every time with
  `DurabilityUnknown` and Windows error 998 (`ERROR_NOACCESS`), and the file
  stayed. In 0.3.0 to 0.9.0 the few bytes that tell Windows to delete a file
  or to set its size were not aligned as Windows demands; where they lay was
  up to the compiler. Seen in an unoptimized build with Rust 1.85. In such a
  build `swap_into` would fail too, after the new store is in place. Making
  or growing a store, a `replace` or an export to files could fail in the
  same way. (Neither was seen.) The bytes are always aligned now: repeat a
  call that failed so.

### Changed

- Windows: a `Directory` whose path is redirected while it is open goes on
  in the folder it opened. Open it again to work in the other.
- Windows: the backend makes no file with a device name (`NUL`, `COM1`,
  `nul.txt`) or a trailing dot or space, nor renames one to such a name.
  `Directory` refused these names already; new is that programs that use the
  `Platform` trait themselves get the refusal too. A file that has a device
  name can still be opened and removed there.

### Added

- `store-io-platform`: `FileName::is_device_name`, whether a name is one
  Windows keeps for a device.

### Documentation

- The guide says that a store's blocks can be larger than 4 KiB and where to
  ask for their size (section 3).
- **A `PowerSafe` drive whose power-loss backup fails while a store is open
  is not noticed** (`docs/DURABILITY.md`, section 11). The drive's health is
  read when the store is opened. After a failure receipts still say
  `PowerSafe`, and no setting of store-io helps: such a drive need not act
  on a flush. Opened again, the store is refused on Linux, but on Windows it
  opens as `FlushRequired`. This holds from 0.3.0 on, 0.9.1 included. Watch
  the drive's health with its own tool; when the backup has failed, stop
  writing and move the data.

## [0.9.0] - 2026-12-30

### Changed

- **Breaking: a caller can no longer make a receipt say `Certified`.**
  `Trust::certificate` and `Trust::with_certificate` are removed. They
  took any number and, on a stack with nothing else against it, made the
  class `PowerSafe`, and so left out the flushes of a drive that might
  need them. store-io now carries its own list of drives that passed its
  power-cut test and matches the probed drive against it (model,
  firmware, capacity, block size, system, file system, one drive with
  only partitions or linear mappings above it; nothing matches on
  Windows, which does not list its layers). This is a correction: no
  drive has been tested yet, the list is empty, and nothing says
  `Certified`. To vouch for a stack store-io calls `Unverified`, use
  `Trust::attestation`: its receipts say `Attested`, and flushes are
  sent.
- **Breaking: names and answers that could mislead**, changed now because
  the 1.0 interface is frozen after this release. The compiler finds every
  place but those marked:

  | Before | Now |
  |---|---|
  | `check_copy(copy, source, CheckOptions)`, the other way round from `copy_store(from, to)` | `verify_copy(from, to, VerifyOptions)`: **swap the arguments**. The wrong way round is `NotWritten(WrongWayRound)` for a copy with its stamp (not for an import, or a copy made before 0.6.3) |
  | `store-io check <copy> <source>` | `store-io verify <old> <new>`, the order `store-io copy` has. `check` still works in 0.9, with a hint, and goes in 1.0 |
  | `AppendRegion::tail()`, `durable_through()` gave 0 when the position was not known (after a reopen, on a read-only open) | `Option<u64>`: `None` when not known |
  | `len()`, `is_empty()` of append and page regions | `size()`: the bytes provisioned, never how much was written |
  | `Slot::read() -> Option<Vec<u8>>` gave `None` for a header that does not decode | `Result<Option<Vec<u8>>>`; and `may_be_older()`. **Not found by the compiler:** `slot.read().map_or(false, \|_\| true)` and the like now say yes for an empty slot; write `slot.read()?.is_some()` |
  | `AppendBatch::append`, `append_with` returned a `u64` that read like a region offset | `BatchOffset`; `pos.record(at)` gives the region offset |
  | `Store::reserve(bytes, tag)`, the other way round from `set_cap(tag, cap)` | `reserve_for(tag, bytes)`: **swap the arguments** |
  | `StoreSet::barrier_each`, `ditto`, `ditto_pages` returned a `Vec` of results | `Each`: indexed and iterated as before, counts (`succeeded()`) and warns when unused. No `len()` or `is_empty()`, which counted the failed ones too: `total()` says it does |
  | `StoreSet::distinct(i, j) -> bool`, a panic for a store not in the set | `Option<bool>` |
  | `StoreSet::iter()` returned a slice's iterator | `StoreSetIter` |
  | `Directory::replace`, `replace_batch`, `remove`, `sync` returned `()` | `DirectoryReceipt`: the durability class and label |
  | `NotFound { what: Slot }` for a missing file of a `Directory` (**not found by the compiler**) | `Named::File` |
  | Tuples in `MetadataReport` (`invalid_entries`, `extra_extents`, `stale_page_agreement`), text in `read_only_reason` | `EntryAt`, `ExtraExtent`, `StalePage`, `ReadOnlyReason` |
  | Reports and what they hold were `Copy` (`ClassDecision`, `SwapReport`, `UnshareReport`, `Unavailable`, `QosReport`, `DomainStats`, `SetStats`, `ScanSummary`, `TagSpace`, `DamagedSlot`, `CopyLosses`, `Outstanding`, `ShadowCommit`, `evidence::FsFacts`, `AtomicFields`, `Timings`), and so were an error's `ErrorContext` and `FirstCause` | `Clone`; a pattern that takes `ctx` out of an error used afterwards says `ref ctx` |

- `Packed`, `Reservation`, `UnshareReport`, `Completion`, `ScanSummary` and
  `ShadowTransaction` warn when they are not used.
- The crates `store-io` is built from are asked for at exactly its own
  version, so an update never mixes two.
- `Error`'s size is no longer part of the documented interface.
- A power-safe certificate counts only while the drive's health log is
  readable and shows its power-loss backup working.
- CI: the crash replay on ext4 and XFS has a second workload, of whole
  files made, replaced and renamed: a `Directory`'s `replace`,
  `replace_batch` and `remove`, `copy_store`, an export and its import, an
  export straight into a store, and `swap_into`. At every state the device
  log shows, and at subsets of the writes a cache could still lose, each
  file and store must be as last acknowledged or as the change under way
  makes it, whole either way. It also writes across two stores of one
  `StoreSet` on that device: a dependent record must never be there
  without the one it depends on. Only the simulator had crashed these
  before.
- CI: the crash replay runs on NTFS too, in a workflow of its own, over a
  small disk of the project's that logs its writes (`logdisk/`). Every
  state that keeps the writes in order must hold every acknowledgement.
  States in which a later page of the file system's journal is kept and an
  earlier one lost can lose acknowledged data on a drive with a volatile
  write cache: PLATFORMS.md, section 3, says what was seen and what to do
  after a power cut.

### Added

- **`AppendRegion::recover(from, record_at)`**: finds the end of a log
  after a reopen and carries on there, in one call. The caller says whether
  a record starts at a place and how long it is. It passes over a record
  that a crash left half written in the middle of a block, behind which the
  next run's records lie, and reports bytes the device cannot read as an
  error, never as the end. A log that may be an older generation is
  refused (below). The guide, section 7, shows it and says what a
  log's records must carry: a checksum taken over the one before it, too.
- `Slot::may_be_older()`: whether a newer version than the one read may have
  been committed and lost. After a crash, and always in format 1, a slot
  whose newest copy had a damaged header served the version before it and
  nothing said so.
- `AppendRegion::may_be_older()` and `accept_older()`, on page regions
  too. See "Fixed".
- `CopyReport::maybe_older` and `ExportReport::maybe_older`: the slots,
  logs and page regions, by name, for which the source said so. `store-io
  copy` lists them and exits with 3.
- `CopyOptions::accept_older` and `ExportOptions::accept_older`
  (`store-io copy --accept-older`): a log or page region that may be an
  older generation is copied as it is, and the copy's is in doubt as the
  source's is. Without it the copy or export is refused,
  `NotWritten(MayBeOlder)`. `RegionInfo::maybe_older` and `next_used` carry
  it through an export.
- An error about a file of a `Directory` other than the one named in the
  call names it (`ErrorContext::file()`).
- `Reason::CertificateDiffers`: the drive's model has a certificate, but
  none covers this firmware, capacity, block format, file system and
  stack. The class and label stay what the evidence gives.
- `StoreReport` (`store-io info`) prints the drive's firmware, capacity
  and block size beside its model.
- `DeviceFacts::capacity`: the disk's or namespace's size in bytes (Linux,
  Windows), if known.

### Fixed

- **A recycled log whose newest header copy was damaged later could be
  taken for an empty one, and written over.** Only the region's header says
  that a recycle started the log again. With its newest copy damaged, the
  open used the one before it, and after a crash nothing said so: the
  records, whole and acknowledged, were not found, and the next append went
  over them. Now `may_be_older()` and the open's report
  (`lost_header_writes`) say it after any close, and `recover`,
  `resume_at`, `grow`, every write to a page region, and a copy or an
  export of the store are refused `NotWritten(MayBeOlder)` until the caller
  recycles the region or accepts the older generation (`accept_older`). A
  recycle in that state, or the first one after accepting, leaves the lost
  generation's number out. Accepting and such a recycle write both copies of
  the header, so that a second loss of the same block hides nothing either.
  The simulator cut the power at every step of a recycle and of a growth,
  whole writes lost and single sectors torn: none looked like such damage up
  to 20 extents (19 growths into new space).
- **Windows: a power cut in the middle of a replace could leave neither the
  old file nor the new one under the name.** NTFS renames over a file in
  two steps. The window is very small, and the new file was whole under
  its temporary name, but `Directory::replace` and `replace_batch` promised
  the old or the new after any crash. Now the finished file first gets a
  free name, `CURRENT.sio9pvx` for `CURRENT` (four characters computed
  from the name); opening the directory, or a `replace` or a `remove` of
  the name, finishes what a crash left, and a `read` finds it before that.
  `swap_into` had the same gap: a store cut short there is now reported
  (`NotWritten(SwapUnfinished)`) by `open` and `create`, and the swap run
  again with the same copy finishes it. A file whose name ends in `.sio`
  and exactly the four characters that belong to the name before them is
  refused by a `Directory` from now on, and taken for such a leftover on
  Windows. A copy is no longer called one to remove where another store was
  made in the place of a cut swap: the answer is `SwapUnfinished`.
- A commit, recycle, release, growth or provisioning waiting for the flush
  of a header or table it had written, when another call's failure poisoned
  the store, returns `DurabilityUnknown`, with that failure's operation and
  code. So does a release that the table already records. They returned
  `Poisoned`, as a call refused before it wrote anything does.
- Format 1: a read of the region table or of a region's header that fails
  once is made again, as in format 2. One failed read could show the store
  as an older table had it, a region made since missing.

## [0.8.1] - 2026-12-27

### Fixed

- Windows: `Directory::remove` could return `NotWritten(AccessDenied)` for
  a file another handle or process had just removed: rarely, under load,
  the open meets the file in the instant its delete ends. It returns
  `NotFound`, as documented. Nothing was changed or lost by it, and a
  second call gave the right answer (0.7.1 and earlier reported it as
  `DurabilityUnknown` and poisoned the handle). Every open of a file by name now looks
  the name up again there, up to 16 times in all and without waiting; a
  file that really refuses access is still reported at once as `AccessDenied`.

## [0.8.0] - 2026-12-27

### Added

- Engine, facade and CLI: **`check_copy`** (`store-io check <copy>
  <source>`) says whether a copy is complete: both stores opened
  read-only and compared, every region's attributes and every byte, then
  the copy's name made durable. `CopyCheck` lists why a copy is not
  complete (`problems`, the first 256, the rest counted) and what the
  comparison could not show (`limits`). Neither store changes, so a copy
  that was checked can still be swapped in. It replaces the comparison
  code of the guide's section 14.
- Engine: a copy or an import leaves an empty file, `store.sio.unproved`
  (`COPY_UNPROVED`), durably, beside the store from before its rename into
  place until the directory sync after it succeeded. After a
  `DurabilityUnknown` there, `check_copy` never calls that copy complete.
  A copy or import that succeeds removes it. The cost: two more directory
  syncs a call. If the mark cannot be made durable the call ends with
  `Io` and nothing is renamed.

### Changed

- Directory and `swap_into`, Windows on a local NTFS or ReFS volume: a
  rename or a remove that is refused access, as for a read-only file, is
  `NotWritten(AccessDenied)`, a new cause, and does not poison the handle:
  such a refusal comes before anything changes (a batch that already
  renamed some files: `PartlyApplied` with that cause). It was
  `DurabilityUnknown`, and still is elsewhere: a network file system may
  refuse after it changed something (Linux's SMB client may remove the
  target first). Calling again does not help until the access is allowed.
  A backend says so through `Platform::refused_unchanged`.

### Fixed

- CLI: `store-io copy` exited with 0 instead of 3 when its output was a
  pipe closed early (`| head`) and the copy had left something out. A
  closed pipe no longer ends a command or changes its exit status.

## [0.7.1] - 2026-12-27

### Fixed

- Windows: a file that another program holds open without sharing deletes
  (virus scanners, indexers and backup tools do so for a moment) stopped
  `Directory::replace`, `replace_batch` and `remove` with
  `DurabilityUnknown` and poisoned the handle, though nothing had changed.
  On local NTFS and ReFS volumes (ReFS not tested) they now return
  `NotWritten(NameBusy)` (a batch that already renamed some files, `PartlyApplied`): nothing was changed, the temporary files are
  removed (best effort) and the handle stays usable. Call again after a
  moment; store-io does not retry by itself. `swap_into` had the same
  fault without a handle to poison, and answers the same for the old store
  or the copy so held: nothing moved, run it again. In every version from
  0.3.0 (`swap_into` from 0.6.3).
- Windows, since 0.6.8: on a drive that is neither local NTFS nor local
  ReFS, a `replace` refused because the file was being deleted could
  remove the new file although the old one was already gone. store-io
  answered `NotWritten(NameBusy)`, "nothing was changed", on every volume;
  NTFS and ReFS check before they change anything, but a file system that
  replaces a file in steps may refuse after the first. No file is known to
  have been lost this way. On such a drive the answer is now
  `DurabilityUnknown` and the handle is poisoned. The new bytes are kept in
  `<name>.sio-tmp`, in the same directory, until the next `replace` of that
  name, which removes them first: open the directory again, `read` the
  name, and if the old file is gone, copy that file before replacing. In a
  `replace_batch` this is the refused item's file; the later items' new
  files are removed and their old files stay. `remove` and the rename
  of `swap_into` ask the same question before they answer `NameBusy`.
- Platform: **`refused_unchanged`**, a provided method (false), says
  whether such a failure is known to have changed nothing.
- Windows: a queue kept its own handle to up to 64 of the files it used
  until the queue closed. A `Directory` so held replaced and removed
  versions of its files, with their disk space, and refused other programs
  that open a file without sharing writes; a `FileSink` held its finished
  data files the same way until it closed. Those handles now close with
  the file. A container was not affected: a store has one file. In every
  version from 0.3.0 (`FileSink` from 0.6.0).
- An export written by a newer store-io in a layout this version does not
  read is `Unsupported(FormatVersion)`, not `Corruption(Metadata)`: it is
  not damaged. No such layout exists yet.

## [0.7.0] - 2026-12-26

### Changed

- Engine and facade: **`StoreOptions` is `#[non_exhaustive]`**, so a
  later release can add an option without breaking callers, and gains a
  `with_*` method for each field. Migration: `StoreOptions { queues: 4,
  ..StoreOptions::default() }` becomes
  `StoreOptions::default().with_queues(4)`; assigning a field of a `mut`
  value and reading any field still work.
- Engine and facade: **`StoreOptions` gains `numa` and `registrar`**, the
  fields `HostOptions` held in 0.6.7. A copy's target and an import's
  store are now placed and registered as their own options ask; in 0.6
  they never were. A copy's source still is not. `dyn Registrar` prints
  as `Registrar`.
- Engine and facade: **`CopyOptions` is `#[non_exhaustive]`**, and so are
  the reports `CopyReport`, `SpaceReport`, `TagSpace`, `ScanSummary`,
  `UnavailableRegion`, `DomainStats` and `SetStats`, which only store-io
  builds. `CopyOptions`, `ExportOptions`, `ImportOptions`,
  `FileSinkOptions`, `FileSourceOptions` and `StoreSinkOptions` gain a
  `with_*` method for each field. Migration: `CopyOptions { store: o,
  ..CopyOptions::default() }` becomes
  `CopyOptions::default().with_store(o)`; a pattern on a report needs
  `..`.
- Core, platform and engine: **the facts, the trust inputs and the queue
  settings are `#[non_exhaustive]`**: `Evidence`, `DeviceFacts`,
  `FsFacts`, `AtomicFields`, `Timings`, `ClassDecision`, `UntornUnit`,
  `Trust`, `QueueConfig`, `RangeState`, and the engine layer's
  `Completion` and `Written`. `Trust` and `QueueConfig` gain a `with_*`
  method for each field. Migration: `Trust { override_refusal: true,
  ..Trust::default() }` becomes
  `Trust::default().with_override_refusal(true)`; a backend starts from
  `Evidence::unknown(platform)` or `RangeState::default()` and assigns
  what it knows.
- Core and engine: **what an open finds of shared blocks is part of the
  evidence** (`FsFacts::shared`), and `decide` reads it there. In 0.6,
  `decide` on a store's reported evidence ignored it and could answer
  `PowerSafe` for a store open at `FlushRequired`; now it gives the
  class the store has. Migration: `StoreReport::shared` is a method,
  `report.shared()`.
- Format and engine: **shadow regions are regions like the others**:
  `RegionKind` has `Shadow` and is `#[non_exhaustive]`, `regions()`
  lists them, and `unavailable_regions()` and `StoreReport::unavailable`
  list one that open could not use. `UnavailableRegion` has `Display`.
  Nothing on disk changes. An import refuses a region said to be of the
  kind (no export holds one yet). Migration: a `match` on `RegionKind`
  needs a wildcard arm, and code that acts on every region `regions()` or
  `unavailable_regions()` returns must expect shadow regions among them.
- Engine and facade: **`Store::repair_unavailable` is
  `release_unavailable`**: it gives a region up, it repairs none. The new
  name also stops a loop written for 0.6 from compiling unread: `for u in
  store.unavailable_regions() { store.repair_unavailable(u.id)?; }` left
  shadow regions alone, and in 0.7 would give those up too. Migration:
  rename the call, and in such a loop decide by `u.kind` and `u.name`.
- Core and format: **what may gain a member is `#[non_exhaustive]`**:
  `ErrorContext`, `FirstCause`, `CopyLosses`, `OsErrorSource`, `Named`,
  `PlatformKind`, `Bus`, `FsKind`, `StackLayer`, `Hypervisor`,
  `observe::Stage` and `observe::Counter`; the platform layer's `IoPath`
  and the engine's `Outstanding` too. `ErrorContext::new`,
  `FirstCause::new` and `IoPath::new` build one. Migration: a `match` on one of the enums
  needs a wildcard arm, a pattern on one of the structs `..`. What
  cannot grow, and why, is listed in `docs/API.md` section 20.
- Core: **`Reason::MountUnread`** says that the mount options or the
  file's flags could not be read; 0.6.6 gave `FsUnqualified` for it. The
  class is the same (`Unverified`). `Reason` and `Missing` are
  `#[non_exhaustive]`. Migration: look for `MountUnread` where you looked
  for `FsUnqualified` to detect unread options; give a `match` on either
  enum a wildcard arm.
- Engine and facade: **one `copy_store`, one report**: whether a copy
  shares the source's blocks is `CopyOptions::share`, and what it shared
  is `CopyReport::shared_bytes`. A report also holds the stamp of the
  copy it reports, so `swap_into`'s `expect` accepts only that copy's
  report; in 0.6 it compared the loss counts alone, and every whole copy
  of any store passed. Nothing on disk changes. So two copies' reports are
  no longer equal (`==`), however alike: compare their fields.
- Engine and facade: **every options type is built the same way**:
  `RegionOptions`, `ShadowOptions`, `ScanOptions` and `StreamOptions` have
  `with_*` builders, and getters of the plain names. Migration:
  `.size(n)`, `.max_size(n)`, `.pages(n)`, `.page_size(n)`,
  `.reserve(n)`, `.depth(n)`, `.lend(n)` and `.class(c)` become
  `.with_size(n)` and so on; `size_bytes()`, `max_size_bytes()`,
  `pages_count()`, `page_size_bytes()` and `reserve_pages()` become
  `size()`, `max_size()`, `pages()`, `page_size()` and `reserve()`.
- Engine and facade: **`Directory` opens by one set of options**:
  `DirectoryOptions` has `create`, `trust` and `max_object` beside
  `open_budget`. Migration: `Directory::open(path, true)` becomes
  `Directory::open_with(path,
  DirectoryOptions::default().with_create(true))`, `open(path, false)`
  becomes `open(path)`, `open_with(path, create, trust)` and
  `open_with_options(path, create, trust, &opts)` become
  `open_with(path, opts)` with `.with_create(create).with_trust(trust)`;
  `dir.with_max_object(n)` becomes the option of that name,
  `Directory::DEFAULT_MAX_OBJECT` is `DirectoryOptions`'s, and
  `DirectoryOptions::new()` is `default()`. The engine crate's one call is
  `Directory::open(platform, path, &opts)`.
- Engine and facade: **`swap_into` takes `SwapOptions`** for its last two
  arguments. Migration: `swap_into(copy, store, Some(&report), false)`
  becomes `swap_into(copy, store,
  SwapOptions::default().with_expect(report))`, `None` leaves `expect`
  out, and `true` becomes `.with_accept_losses(true)`.
- Engine and facade: **`Store::regions` returns `RegionEntry`** (`name`,
  `kind`), not a pair, so that it can say more later. Migration: `for
  (name, kind) in store.regions()` becomes `for r in store.regions()`
  with `r.name` and `r.kind`.
- Engine and facade: **`StoreOptions::t3_pool_threads` is
  `submit_pool_threads`**, the name `Store::submit_pool_threads` has.
  Migration: rename the field and `with_t3_pool_threads`.
- Engine and facade: **`Chunk::range` is `range_index`** (it returns an index), and
  **`RegionInfo::to_bytes` returns a `Vec<u8>`**, not an array of the
  record's length today. Migration: rename the call; borrow the vector
  where the array was borrowed, and store its length with it (a later
  record may be longer).
- Core and facade: **a histogram's buckets are read by
  `Histogram::buckets()`**, a slice, and `store_io::observe` exports what
  reads a snapshot: `Counter`, `Histogram`, `SAMPLE`, `Snapshot`, `Stage`,
  `bucket_upper_ns` and `enabled`. Migration: `h.buckets` becomes
  `h.buckets()`, `BUCKETS` its length; `bucket_of` and `Observer` are the
  core crate's.
- Core, format and facade: **the enums that say what a store promises can
  grow**: `DurabilityClass`, `ReceiptLabel` and `DurableOpen` are
  `#[non_exhaustive]`, and each has a question whose answer stays right for
  a case your version does not know: `class.at_least(floor)`,
  `label.is_backed()`, `durable_open.proceeds()`. So are `FillPattern`, `OsCacheMode`, `Privilege`, `DeviceId`,
  `DeviceIdentity` (built by `DeviceIdentity::new`), `submit::Rejected`
  and the `Unreadable` variant of `ScanItem`. Migration: ask the question
  instead of matching, or add a wildcard arm that does what the weakest
  case's does; end the two patterns with `..`. For `FillPattern`, match
  the patterns you can write and refuse any other: filled as another one,
  a region would hold the wrong bytes.
- Core, engine and facade: **the fields of `Error::UnsafeDevice`,
  `Unverified`, `Unsupported`, `NotFound`, `AlreadyExists` and
  `PartlyApplied`, and of every `Repair`, can grow**. Migration: end a
  pattern on one with `..`; build the errors with `Error::unsupported(what)`
  and its like (a `Repair` is only the store's to build).
- Core, engine and facade: **options and `SinkError` are `Clone`, no
  longer `Copy`**: `RegionOptions`, `ShadowOptions`, `ScanOptions`,
  `StreamOptions`, `SubmitterConfig` and `Trust`, as `StoreOptions`
  already was, so that an option can later hold more than a number.
  Migration: `.clone()` where one is used twice.
- Engine and facade: **`verified_up_to` holds `VerifiedUpTo`** (`name`,
  `len`) in `CopyReport` and `VolumeFacts`, not a pair. Migration: `for
  (name, len) in &r.verified_up_to` becomes `for v in &r.verified_up_to`
  with `v.name` and `v.len`.
- Facade: **`Store`, `StoreSet` and `Directory` no longer deref to the
  engine's types**, whose every public method was so part of this crate's
  API. Each has the same methods of its own, documented with it, and a
  `StoreSet` gives back `store_io::Store`s. Migration: none for calls on
  them; a function of yours that takes the engine's type takes `store_io`'s.
- Facade: **the engine crate is behind the feature `engine`**, off by
  default: `store_io::engine`, `NativePlatform`, `Store::engine()` and the
  conversions between a `Store` and the engine's, all outside the promise.
  Migration: `features = ["engine"]` if you use one of them; wrap an
  engine store with `Store::from` before a `StoreSet` takes it.
- Engine and facade: **`FileSink::create`, `FileSource::open` and
  `StoreSink::create` are gone from the types**: they took a platform,
  which only the feature `engine` can name. Migration:
  `store_io::file_sink(dir, opts)`, `file_source` and `store_sink`; on the
  engine crate `file_sink(platform, dir, opts)` and so on.
- Engine and facade: **a submitter's dependencies across devices are the
  set's to check**: `set.submit_append_after(&mut submitter, ..)` and
  `set.submit_write_after(&mut submitter, ..)`. Migration:
  `submitter.append_after_in(&set, ..)` and `write_after_in(&set, ..)`
  become those.
- Facade: **every type in a signature has a name in `store-io`**:
  `store_io::evidence` has what an `Evidence` is made of, the root
  `MetadataReport`, `DamagedSlot`, `SlotDamage` and `Healed`; and a
  submitter's `Waker` has `wake()` itself, so `submit::Wake` is gone.
  Migration: delete `use store_io::submit::Wake`. All that 1.0 will
  promise is listed, with its signatures, in `dev/api.txt`, and CI fails
  when the code and the list differ.
- Platform: **`RangeState` carries `shared_bytes`**, from the one reading
  of the extent map; an open that finds sharing reads the map once, not
  twice.
- Engine: **an export to `FileSink` on NTFS and ReFS writes up to 1 MiB
  at once while the device group does not pace** (no commit is active, or
  pacing is off), not 256 KiB. NTFS performs a new file's writes one at a
  time, so fewer, larger writes are usually faster: on the development
  PC's NTFS drive the medians of four comparisons, 256 MiB in 34 regions,
  were 1.7 to 2.5 times the old ones (150 MB/s against 88 in G21's own
  measurement, 40 exports each). That drive's rate moves several-fold
  within minutes, and in one of G21's four runs the old code was the
  faster. G21's 80% of fio is still far off on Windows. ReFS
  is taken to behave the same and was not measured. Beside paced
  commits, and on every other file system, nothing changes.

### Fixed

- Engine: **a slot's or region header's newest copy that reads as zeros is
  reported** in `MetadataReport::lost_header_writes`, after a crash too,
  unless it was the pair's second version, which cannot be told from one
  never written. The older version was served and nothing said so, in 0.5
  and 0.6. An erased older copy is listed too, as the blank cannot show
  its age.

### Removed

- Core: **`Error::Fenced`**, which nothing ever returned: ownership is
  the operating system's lock with the acquire barrier (D-049), so no
  handle can be fenced. Migration: delete the match arm (`Error` is
  `#[non_exhaustive]`, so a wildcard arm is already there).
- Core: **`decide_shared`**: set `FsFacts::shared` and call `decide`.
- Core: **`observe::STAGES`** and `observe::COUNTERS`, array sizes no
  caller needs: `Snapshot` answers by `Stage` and `Counter`.
- Platform: **`Platform::shared_bytes`**: `RangeState::shared_bytes`. A
  backend that had it returns the count from `range_state`.
- Engine and facade: **`Store::shadow_regions`** and
  `unavailable_shadow_regions`, `StoreReport::unavailable_shadow`,
  `UnavailableShadow` and `Repair::ShadowEntryReleased`: use
  `regions()`, `unavailable_regions()`, `StoreReport::unavailable`,
  `UnavailableRegion` and `Repair::EntryReleased`, and select
  `RegionKind::Shadow`.
- Engine and facade: **`copy_store_shared`** and `SharedCopy`.
  Migration: `copy_store_shared(from, to, opts, share)` becomes
  `copy_store(from, to, opts.with_share(share))`, and `r.copy.bytes`
  becomes `r.bytes`.
- Engine and facade: **`HostOptions`**, `Store::create_with_host`,
  `open_with_host` and `open_readonly_with_host`. Migration:
  `create_with_host(path, opts, HostOptions::default().numa(p))` becomes
  `create(path, opts.with_numa(p))`, and `.registrar(r)` becomes
  `.with_registrar(r)`. `open_with_host` becomes `open_with`, and
  `open_readonly_with_host` becomes `open_readonly_with` (the engine's
  `open` and `open_readonly` take the options themselves).

## [0.6.8] - 2026-12-26

**Do not delete a source store because a copy or an import returned
`AlreadyExists`.** The docs of `copy_store` (0.5.0 to 0.6.7) and of
`import` (0.6.0 to 0.6.7) said that after `DurabilityUnknown` you could
run the call again, and that `AlreadyExists` then means the store is in
place. That is wrong: any file named `store.sio` in the target gives that
error, another store's or a broken one included, and on Windows one still
being deleted. What to do instead:

- After `AlreadyExists` or `DurabilityUnknown`: keep the source, delete
  nothing, and copy again into another, empty directory.
- Before removing any source: open the copy with `Store::open` (which also
  makes its name durable; `open_readonly` does not), compare it with the
  source, and only then remove the source. `docs/GUIDE.md`, section 14,
  has the code.
- If you already removed a source on that advice: open the target now and
  check its regions against your own records or a backup. If it is not
  your store, stop writing to the disk the source was on.

The advice was wrong, not the code: no copy or import changes its source.

### Added

- CI: **flush sharing per stack** (PLANNING R5.14, exit criterion 3),
  in the crash-replay job on ext4 and XFS: on a `dm-log-writes` log of
  its own, whether a barrier through one file makes another file's
  unsynced writes durable (a file's blocks overwritten in place, a file
  extended, a file newly created), each barrier made two ways (a store's
  form: an overwrite and `fdatasync`; and an extending write and
  `fdatasync`). The outcomes are printed as a table in the job's log and
  summary and never asserted: store-io shares no flush across files. The
  step fails only if the probe cannot run. `docs/PLATFORMS.md`, "Flush
  sharing per stack".
- CI: **G19n** in G19's variants leg (PLANNING R5.14's sporadic commits
  with no hold, D-194), published and never gated: 20 commits one every
  7 s with no `CommitHold` (the group quiet before each) beside the
  background writer at depth `background_unpaced` (16: up to 4 MiB of
  256 KiB pieces ahead of a commit), the commits' latencies and the
  pieces in flight ahead of each beside idle p99. The leg fails if it is
  not REPORTED (an integrity failure fails it).
- Docs: `docs/API.md` lists every public item 0.6 added: background
  I/O and pacing (section 16), read streams and prefetch (17), export and
  import (18), copies that share blocks (19), the `StoreOptions` fields
  of 0.6, and the platform methods of 0.6. `docs/GUIDE.md` section 19,
  background work: pacing, read streams, export and import.
- Core: **`NotWrittenCause::NameBusy`**: a `Directory` replace whose
  target name another handle or process is removing (Windows keeps a
  removed file's name until the remover's handle closes, or on a volume
  without POSIX delete semantics until its last handle closes): the
  rename changed nothing. A cause of its own: nothing was refused and I/O
  was issued, so no existing cause fits. `errno::is_delete_pending` tells
  the error (`ERROR_DELETE_PENDING`, `STATUS_DELETE_PENDING`).
- Core: **`Error::PartlyApplied { done, cause }`**: a batch stopped
  partway with every target's state known, its first `done` changes made
  and durable, the next refused for `cause`; this call poisoned nothing.
  Not `NotWritten`, which promises no target changed; today only
  `Directory::replace_batch` at a busy name after `done` renames.
  `NotWritten`'s contract now reads "refused before any target changed"
  (a `Directory` change's temporary files are the library's scratch,
  removed again), and `NotWritten(NameBusy)` displays "targets
  untouched"; every other cause's text is unchanged.
- Simulator: **`World::set_fail_rename`** and `World::replace_renames`:
  the n-th rename over a name fails with a given error, renaming
  nothing. On `World`, not `FaultPlan`, whose fields callers may set in a
  struct literal.

### Fixed

- Linux: **a btrfs file system with a member not seen whole paces as
  unknown**. When a member sat on an array with a disk the probe could not
  reach, or on bcache, the store was paced with the disks that were found
  and apart from the one that was not. Pacing only: the class and the
  receipts never used that list.
- Windows: **a call that meets a file being deleted reports the name
  gone**, not a refusal. Between a remove's POSIX delete and the close of
  its handle (or while a legacy delete waits for the file's last handle)
  the name is delete-pending, and `CreateFileW`, `DeleteFileW`,
  `CreateDirectoryW` and a rename over it fail `ERROR_ACCESS_DENIED`, as
  a real refusal does; the NTSTATUS the call left
  (`STATUS_DELETE_PENDING`, read with `RtlGetLastNtStatus`) now tells
  the two apart. An open of an existing file (a `Directory` read, a
  `Store::open`, a file identity read, a remove) gives
  `ERROR_FILE_NOT_FOUND`, so a read racing a remove of the same name
  returns the old bytes whole or `NotFound`, never `Io(Open, 5)`; a
  create, a new directory or a rename over the name gives
  `ERROR_DELETE_PENDING`. A rename that may not replace (a copy or an
  import putting its store in place) finds the name taken,
  `AlreadyExists`: Server 2025 says so itself, and a newer Windows 11
  names the deletion, which was `DurabilityUnknown`. A real refusal (a
  read-only file opened for writing, a directory opened as a file) stays
  `ERROR_ACCESS_DENIED`.
- Docs: `Directory::remove` says that **two removes of one name racing can
  both be `Ok`** on Windows and macOS (seen on CI's APFS): the name is
  gone, but an `Ok` does not say which call removed it.
- Engine: **a `Directory` replace racing a remove of its name on Windows
  is refused, not unknown**: its rename over the delete-pending name
  changed nothing, so it fails `NotWritten(NameBusy)` with its temporary
  file removed, where it returned `DurabilityUnknown` and poisoned the
  handle. `replace_batch` stops at that item, unpoisoned, later items not
  tried and their temporary files removed: `NotWritten(NameBusy)` when
  nothing was renamed yet, else `PartlyApplied` with the renames before
  it flushed and durable (`renamed` and `done` exact, kept through `?`).
- Windows: **a remove whose file another handle deleted meanwhile is
  done**. Its open landed first, then a remove or a replace over the
  name finished, and its delete failed `STATUS_FILE_DELETED`, which
  poisoned the handle with `DurabilityUnknown(Unlink, 5)`; the remove now
  takes effect before the other change (`Ok`, the directory still
  flushed).

## [0.6.7] - 2026-12-26

### Added

- Engine and facade: **NUMA placement** (V12, PLANNING R5.11) and a
  **memory registrar** (R5.12's cluster hook), through
  **`HostOptions`** (`#[non_exhaustive]`; `numa(NumaPolicy)`,
  `registrar(Arc<dyn Registrar>)`) and **`Store::create_with_host`**,
  **`open_with_host`** and **`open_readonly_with_host`** (engine and
  facade; the existing entry points equal them with
  `HostOptions::default()`). A separate type because `StoreOptions`
  cannot gain fields in 0.6.x without breaking literal constructors; its
  fields join `StoreOptions` at 0.7. **`NumaPolicy::DeviceNode`** places
  the store's pool on the NUMA node the device reports before anything
  touches it (Linux `mbind(MPOL_PREFERRED)`: the node first, another
  only when it has no free page; Windows `VirtualAllocExNuma`) and
  restricts its flush thread, started at create or open, to the node's
  CPUs; macOS places nothing. Never a failed open: what placement came
  to is in **`StoreReport::numa`** (**`NumaReport`**: `policy`, `node`,
  `arena`, `flush_thread()`, each a **`NodePlacement`**: `NotAsked`,
  `NoNode`, `NoThread`, `Unsupported`, `Placed`, `Failed`), printed by
  the report when asked. On a one-node machine whose device reports
  node 0 it binds to the only node, which changes nothing (reported
  `Placed { node: 0 }`). The registrar
  (**`Registrar`**, from `store-io-buf`: `register(base, len)` and
  `unregister(base, len)`, no-op defaults) hears every arena the store
  maps (its pool, the open's metadata pool, its direct-write slots) once
  after it is placed and protected, and the same range again before it
  is unmapped (when the last buffer taken from it drops), on every path,
  failed opens included; it must not panic or call back into the store.
  Nothing for persistent memory.
- Buffers: **`BufPool::with_placement`**, **`Placement`** (`on_node`,
  `with_registrar`), **`BufPool::binding`** and **`NodeBinding`**,
  **`Arena::placed`** and **`Arena::binding`**; a pool's `Slots` are
  placed and registered as the pool is. **`Registrar`**.
- Platform: provided method **`Platform::set_thread_node`** (default
  `None`): Linux the node's sysfs `cpulist` and `sched_setaffinity`;
  Windows `GetNumaNodeProcessorMaskEx` and `SetThreadGroupAffinity`
  (the node's primary processor group). Simulator:
  `World::set_thread_node_result`, `World::thread_node_calls`.

## [0.6.6] - 2026-12-26

### Added

- Engine and facade: **many-file directory mode** (V11).
  **`Directory::replace_batch`** replaces many files with one directory
  flush (every new file written and flushed, then every rename in batch
  order, then one flush); not atomic across files, each file old or new
  whole after a crash; a name twice refused `NotWritten(InvalidOptions)`
  before anything is written; a failure reports **`BatchError`**
  (`error`, `renamed`: the renames done); a failed write, length update
  or flush of a new file, and any failure from the first rename on,
  poison the handle. `read` keeps up to
  **`DirectoryOptions::open_budget`** files open (default 64; 0 refused
  `NotWritten(InvalidOptions)`), least recently used closed first,
  dropped by every `replace`, `replace_batch` and `remove` through the
  handle of a name that may be the same file, with no lookup by name
  per cached read; **`Directory::forget`** drops one after a change made
  elsewhere. **`Directory::open_with_options`** (engine and facade).
  Crash enumeration of a batch on the simulator (also at 512-byte
  sectors, and renaming by name).
- Platform: **`Platform::renames_by_name`** and
  **`Platform::rename_replace_closed`** (default methods: false and
  `None`; Linux and macOS rename by name), so a batch closes each new
  file once flushed there. Simulator: `World::set_renames_by_name`.

### Changed

- Engine: directory names are compared as a file system may compare
  them when checking for the directory's own files: characters it may
  take for ASCII are folded to it (`ſ` for `s`, `ı` for `i`, Kelvin `K`
  for `k`, and the fullwidth forms U+FF01 to U+FF5E, the one dot leader
  U+2024, the small full stop U+FE52 and the small hyphen-minus U+FE63
  that ZFS with `normalization=formKC` takes for their ASCII), so `x.sıo-tmp` and
  `x．sio-tmp` are refused (`NotWritten(InvalidName)`) as `x.sio-tmp`
  is. Migration: an existing file with such a name can no longer be
  read, replaced or removed through `Directory`; rename it by other
  means (on NTFS it already named the temporary file of `x`). A
  directory handle's read cache now also drops non-ASCII names on a
  change of an ASCII name, and every name on a change of a non-ASCII
  one. `replace_batch` compares names for duplicates with each
  character's uppercase lowercased, so `ς` and `σ`, or `ß` and `ss`,
  are one name, even on a case-sensitive file system.
- Linux: evidence that could not be read never raises the class, and
  every disk under a store counts. **A store that opened before may now
  be refused as `Unverified`** (or `Unsafe`, the failed-backup case);
  an attestation (`Trust::attestation`) lifts `Unverified`:
  - Mount options or file flags that cannot be read (`/proc` hidden or
    cut down, as by systemd's `ProcSubset=pid`, or a chroot):
    `Unverified`, reason `FsUnqualified`, the missing item listed. They
    were taken as harmless, so `nobarrier` could go unseen.
  - Any disk of an array that cannot be reached, or an ext4 journal, XFS
    log or realtime device on another disk that cannot be found:
    `Unverified`.
  - An ext4 without a journal: `Unverified`, reason `WeakErrorMode`, as
    documented; nothing set it.
  - A disk whose backup has failed and that gets no flush: `Unsafe`,
    reason `BackupFailed` (`FlushRequired` before).
  - A layer of unknown kind, LVM RAID, DRBD or bcache in the stack:
    never `PowerSafe`; DRBD is refused as remote.
- `DeviceFacts` of a store over several disks are those of all of them:
  the weakest cache facts, the largest block sizes, no atomic unit, a
  model and firmware only where they agree. They were the first disk's.

### Fixed

- **Linux: the class of a store on an array came from its first disk
  alone** (MD, or a logical volume across disks): with a first disk that
  has no volatile cache, the store could be `PowerSafe` while other
  disks held acknowledged writes in theirs. The weakest member decides
  now, an XFS log or realtime device included.
- **Linux: a flush dropped above the disk was counted as delivered.** A
  volume (LVM, dm-crypt) set up while its disk's cache was off keeps
  dropping flushes after the cache is turned on; the probe read the
  disk's own mode only. The modes of all devices above a disk count now.
- Linux: dm-integrity (its journal is in memory until a flush), LVM's
  VDO pools and LVM RAID members were taken for plain mappings.
- `Trust::attestation` lifts an `Unverified` whose only reason is
  `CacheStateUnknown`, as documented; it did not.
- A device without a volatile cache under a volume that takes flushes
  (LVM thin on an enterprise drive) is `FlushRequired`; it was refused.

### Performance

- A write whose data fills its blocks no longer calls the C library to
  zero an empty tail, which on CPUs with AVX-512 could cost about as
  much as the rest of the write path: `PageRegion::write_durable` of
  4 KiB, its system calls made free, took 222 ns of CPU before and
  103 ns after (Ryzen 9 9950X3D, Linux in WSL2, glibc 2.39).

## [0.6.5] - 2026-12-25

### Added

- Format: **`shadow`** (shadow paging, region kind 4, V10;
  `docs/FORMAT.md` section 22): the root (version, log position, the
  caller's root bytes, D directory entries) carried in a header slot's
  payload, directory and map pages (`SIOSHDIR`, `SIOSHMAP`) of 16-byte
  entries (version, physical page, CRC-32C), `Geometry`, the header
  codec (`ShadowHeader`), the table entry (`ShadowEntry`, `check_entry`,
  `to_raw`), and the judge in two steps (`prepare`, then
  `Prepared::judge` walking both roots' trees through the caller's
  reads into the caller's buffers): which root is used, and the
  rollback (`Loss`, `RollbackCause`) or why the region cannot be used.
  The version, generation and stamp rules (`next_generation`,
  `commit_version`, `accept_generations`, `stamp_version`). A twin flag
  (bit 1 of the root's flags) marks a slot whose partner, one generation
  up, holds the same root, so provisioning, copy and accept never read
  as a loss. `slot::header_writer` and `HeaderWriter` (a damaged slot's
  generation, owner generation and `ro_compat_flags`);
  `meta2::RawEntry::check_flags` and `check_shared` (the checks every
  kind shares, factored out of `check`; unchanged for kinds 1 to 3).
  Fuzz targets `shadow_root`, `shadow_dir`, `shadow_map`, with seeds.
- Engine and facade: **shadow regions** (V10): logical pages changed
  only by transactions, each commit a new version, a crash leaving the
  old one or the new one whole. `Store::provision_shadow_region(_with)`
  and **`ShadowOptions`** (pages, page size up to `max_io`, reserve:
  twice the pages by default), `shadow_region`, `shadow_regions`,
  `unavailable_shadow_regions`. **`ShadowRegion`** (`begin`,
  `snapshot`, `version`, `rollback`, `accept_rollback`, `release`,
  `oldest_snapshot`, `free_pages`, accessors); **`ShadowTransaction`**
  (`write` copy-on-write with room for the commit reserved at each
  write, `read` of its own writes, `commit`, `commit_at` with a log
  position; `NotWritten(RegionFull)` leaves it usable; dropped, it
  gives its pages back); **`ShadowCommit`** (version and receipt);
  **`ShadowSnapshot`** (one version held, its pages kept from reuse,
  every tree and data page CRC-checked at each read). The open judges
  both header slots of each region, reports a rollback
  (**`ShadowRollback`**, **`ShadowLoss`**, **`ShadowCause`**, in
  `MetadataReport::shadow_rollbacks`) or lists the region as unavailable
  (**`UnavailableShadow`**, `StoreReport::unavailable_shadow`; its name
  reserved, `repair_unavailable` releasing it). A region with a rollback
  reported refuses commits until `accept_rollback` (re-judged first,
  then two durable header writes; `Repair::ShadowRollbackAccepted`).
  `copy_store` copies shadow regions from their root used, checking the
  copied tree before the target region exists, and refuses one with a
  rollback reported; `copy_store_shared` never shares their blocks
  (with `ShareBlocks::Require` a store holding one is refused
  `NotWritten(NotReady)` naming it, before anything is created and
  before the clone checks, so even where `Unsupported { what: Clone }`
  would follow); `export` refuses a store holding one, `export_with` a
  selection naming one. `RegionKind` is unchanged (a
  shadow variant waits for 0.7). Core: `NotWrittenCause::RollbackPending`.
- Format: feature **`__test-oracle`** (unstable, for this workspace's
  tests only): the writer simulation and the ledger of what an open may
  serve and must report, shared by the format's and the engine's tests.
  Engine tests: crash enumeration of provisioning, commit, accept and
  release (also at 512-byte sectors, where a header slot tears), a
  seeded model of the engine against that oracle, and 10,000 commits
  with no page lost. Fuzz target `shadow_open`.

### Changed

- CI: the Mutation workflow runs its list in eight shards (six in
  0.6.3), each well inside its time limit as V10 lengthened it.

## [0.6.4] - 2026-12-25

### Added

- Engine and facade: **`AppendRegion::combining()`** and
  **`CombiningRegion`** (write combining, V9): small records from any
  number of callers copied back to back into one tail in memory (one
  pooled buffer of `max_io` bytes) and written together as one append of
  whole blocks, when the next record does not fit, at `flush_through` or
  `sync_through`, and when the last handle drops. A thousand 64-byte
  records and one `sync_through` are one 64 KiB write and one flush.
  `append` returns a **`Packed`** (the record's offsets, checked like a
  ticket); `flush_through` returns its own `WriteTicket` only once the
  record's write completed; reads of bytes still in the tail are served
  from it. The claim lives in the frontier's tail word, taken with
  nothing in flight: while any handle lives every other append to the
  region (`append`, `append_after`, batches, `Submitter` appends),
  `resume_at`, `recycle` and `release` are `NotWritten(InvalidOptions)`,
  each refused before the region's gate closes. A record not yet written
  is lost on a process crash as well as a power loss; a tail write that
  fails at the last handle's drop poisons the store.

## [0.6.3] - 2026-12-25

### Added

- Format: **`stamp`** (`SourceStamp`, `OtherSlot`, `Losses`, `StampError`,
  `decode`, `FILE_NAME`, `MAGIC`, `VERSION`, `LEN`; V8a): the source
  stamp a copy will leave beside itself for a swap (`store.sio.source`,
  `docs/FORMAT.md` Part IV): the source container's file identity, its
  volume id and volume record as read (the winning slot's object
  generation, `meta_seq`, owner generation and clean close, and the
  other slot's state: blank, valid with its generation, or damaged), the
  copy's volume id and both its volume slots' generations as left
  closed, and what the copy could not carry across. 192 bytes; magic,
  version, length and CRC-32C checked before any field, every reserved
  byte and unknown flag zero, so a stamp that decodes has one encoding.
  Fuzz target `source_stamp`, with seeds.
- Platform: provided method **`Platform::rename_across`** (V8c1): a file
  renamed from one directory over a name in another, atomically, both on
  one file system, durable once both directories are synced; `None`
  where the platform has none (the default). Linux and macOS `renameat`;
  Windows a POSIX-semantics rename by the open handle (open handles of
  the replaced file keep working; a volume without such renames is
  `None`). The simulator makes each directory's entry durable at its own
  sync, so a crash between the two syncs leaves the file under both
  names (the target directory synced first) or neither, renames one name
  of a file over another of it as POSIX does (not at all), and refuses a
  read-only or stale handle as Windows would.
- Core: **`errno::is_cross_device`**: `EXDEV`, Windows
  `ERROR_NOT_SAME_DEVICE`, `STATUS_NOT_SAME_DEVICE`.
- Conformance: the scenario **`rename_across`**: the name holds the
  renamed file (its identity and bytes), the old name is gone, and a
  reader of the replaced file keeps its bytes; a platform without the
  rename passes with nothing more to check (the native backends are
  tested to have it).
- Core: **`NotWrittenCause::SwapPending`**: a copy or an import into a
  directory holding a source stamp and no store (a swap out of it not
  finished, or a copy moved away without its stamp).
- Engine and facade: **`swap_into(copy_dir, source_dir, expect,
  accept_losses)`** (copy-and-swap, V8c2): puts a copy made by
  `copy_store` in its source's place in one rename, only if neither
  store changed since the copy (its source stamp compared under both
  stores' locks: the source held shared, so its readers keep the old
  store, the copy exclusively), then syncs the source's directory, the
  copy's, and removes the stamp. Run again after a crash, it finishes.
  One directory given as both is `NotWritten(InvalidOptions)`.
  `SwapReport { losses, resumed }`, `SWAP_LOCK`
  (`store.sio.swap-lock`). Core: `NotWrittenCause::SourceChanged`,
  `NoStamp` and `LossyCopy`. **`CopyReport::losses()`** and
  `CopyLosses`: a report's loss counts, as the stamp records them.
- CLI: **`store-io swap [--accept-losses] <copy> <store>`**.

### Changed

- Engine: **`copy_store` leaves its source stamp** (`store.sio.source`,
  V8b) beside the copy, written durably before the rename: the source's
  file identity and volume record as the copy read it, the copy's
  volume slots as closed, and the report's loss counts. The copy's clean
  close is now explicit and fallible: a close or a stamp that fails
  fails the copy (before, a failed close left a whole copy that opened
  as not closed cleanly). A leftover stamp beside a temporary store is
  removed with it, the stamp first and durably; one alone refuses a copy
  or an import into the directory (`SwapPending`). Built by
  `copy_store_shared` too.
- Build: the simulator and the format codecs are built at `opt-level = 1`
  in this workspace's test builds (debug assertions and overflow checks
  stay on): the crash enumerations run in about a quarter of the time.
  Rust 1.101 had made them 1.8 times slower on CI's Linux runners.

## [0.6.2] - 2026-12-12

### Added

- Core: **`evidence::SharedExtents`** and **`decide::decide_shared`**
  (D-198): whether a store's blocks may be shared with another file (a
  range clone). Sharing that may exist adds an allocating layer and caps
  the class at `FlushRequired`; it never raises one. `decide` is
  `decide_shared` with `SharedExtents::NotAsked`, unchanged.
  `Capability::Clone`.
- Platform: provided methods **`Platform::clone_range`**,
  **`Platform::unshare_range`** (`None` where the platform has no such
  call) and **`Platform::shared_bytes`** (`Ok(None)` where it cannot
  tell). Linux implements them: `FICLONERANGE`, `fallocate` with
  `FALLOC_FL_UNSHARE_RANGE`, and the bytes in extents FIEMAP marks
  shared (`None` past the walk's bound, with no extent map, or on a
  file system not known to mark every shared extent, such as a network
  or FUSE one; there `range_state` reports `shared` unknown unless an
  extent is marked). A clone or an unshare into a read-only handle is
  refused `EBADF`, a range past either file's end `EINVAL` (a length of
  0 included), and one of no bytes inside does nothing.
- Core: **`errno::is_clone_unsupported`**: whether a clone's error means
  the files cannot share blocks (no clone in the file system, or two file
  systems: `EXDEV`, `ENOTTY`, `EOPNOTSUPP`, and the macOS and Windows
  codes), so a copy may fill instead; `EINVAL` and every other code is a
  failure.
- Conformance: the scenario **`range_clone`**: a clone shares bytes, a
  write into the target leaves the source's, an unshare keeps the
  target's with nothing shared; a misaligned clone, one past the
  target's end or one into a read-only handle fails, and the target
  keeps its size. A platform or file system with no clone passes with
  nothing more to check.
- Engine: **`StoreReport::shared`** and **`StoreReport::shared_bytes`**
  (D-198): whether the container shares blocks with another file (a
  reflink copy, a range clone), as a writable open read its extent
  map, and the bytes shared where the platform counts them. Asked only
  of a store that opens, on a file system that can share blocks and
  does not copy on write anyway; a create, a read-only open, a raw
  device, ext4, NTFS, ntfs3, F2FS, FAT, HFS and tmpfs are `NotAsked`. An
  extent map that cannot be read whole, or an error reading it, is
  `Unknown` and never fails the open. The report prints a `shared
  blocks` line when asked.
- Engine: **`Store::unshare`** and **`UnshareReport`** (D-198, V7d): gives
  the container blocks of its own where it shares them, in pieces of a
  background call (a fill's: its piece while the device group paces,
  larger while commits are quiet, at most 1 MiB), skipping pieces whose
  map reads nothing shared (an unshare allocates a piece's holes). Each
  piece's map is read again and the piece admitted and unshared under
  the metadata lock, so a release's punched extents are not allocated
  again. Once an unshare was tried, one full flush makes it durable,
  also when a piece failed (a failed unshare may have done part of its
  piece), and the map is read again. The bytes never change: a failure
  part way (out of space included) poisons nothing; a poison set by
  another operation stops it before its next piece or its flush, and it
  returns `Poisoned`. The class stays until the next open.
  `NotAsked` (nothing done) where the file system never shares blocks
  or copies on write anyway; `Unsupported { Unshare }` where it has no
  unshare. `SharedExtents` and `UnshareReport` are re-exported by
  `store-io`.
- Simulator: **shared blocks** (`World::set_shared_blocks`): a range
  clone shares the source's blocks with the target, a write, unshare,
  punch or truncation into a shared range takes it out (a write or an
  unshare needing space first, `ENOSPC` included), and a clone or a
  break of sharing is durable at its file's `flush_all`, so a crash
  before it undoes it. A write into a range whose sharing changed and
  has not settled is not durable at once even on a power-safe device; a
  `dsync` write leaves the sharing for good at once. The model may
  over-report sharing after a crash, never under-report it.
  `range_state` reports `shared`. `World::set_unshare_error` makes every
  unshare fail with an errno; `World::range_states` counts extent-map
  reads. `World::set_clone_error` makes clones past a count fail with an
  errno, `World::set_clone_block` sets the clone block the platform
  reports (by default the logical block while blocks are shared), and
  `World::clone_calls` counts the clones asked for. A clone carries the
  source's holes across.
- Platform: provided method **`Platform::clone_block`**: the block a
  range clone's offsets and length must be whole ones of on a file's
  file system (`Ok(None)` where the platform does not tell it, the
  default). Linux: `fstatfs`'s `f_bsize` (`None` for a value that is not
  a power of two).
- Core: **`Op::Clone`**, a range clone's failure; **`errno::is_clone_refused`**:
  whether a range clone's error may mean only that two files cannot share
  blocks (an `is_clone_unsupported` code, `EINVAL`, `EPERM`).
- Engine: **`copy_store_shared`**, **`ShareBlocks`** (`Never`, `Prefer`,
  `Require`) and **`SharedCopy`** (D-198, V7e): `copy_store`, each
  region's data sharing the source's blocks (range clones, in admitted
  pieces of a background call of at most 16 MiB) instead of being
  written, durable before its header. Only from a format-2 source closed
  cleanly, not frozen, with nothing left out, lost, stale, copied in
  full or possibly superseded, whose clone block divides the store's
  block; else `Prefer` writes the copy and `Require` is refused before
  anything is created (`NotWritten(NotReady)` for the source,
  `Unsupported { Clone }` for the platform). A region whose source data
  holds a hole or an unwritten extent (a sparse-aware restore) is
  written (`Prefer`) or refused naming it (`Require`). The first clone
  refused (no clone, another file system, `EINVAL` or `EPERM` for two
  files that cannot share) writes every region from then on
  (`Prefer`), its placement given back, or fails (`Require`,
  `Unsupported { Clone }`); a later clone that finds no sharing, or one
  that fails, fails the copy (`Unsupported { Clone }`, `NoSpace`, `Io {
  op: Clone }`), leaving no store under the target name (its temporary
  store, sharing the source's blocks, is removed by the next copy into
  the directory). The cloned span is verified but for its sharing. The
  source's shared data is never read: an unreadable block is not found
  (a written copy fails `Corruption(MediaError)`), and is lost to both.
  On a file system that does not copy on write anyway (XFS) both
  stores' next writable opens find the sharing. `copy_store` is
  `copy_store_shared` with `Never`, unchanged. Re-exported by `store-io`
  (`store_io::copy_store_shared`).

### Changed

- Engine: a writable open of a power-safe store on XFS whose container
  shares blocks with another file (a reflink copy) now opens
  `FlushRequired` (D-198): an overwrite of a shared block allocates, so
  the write is not durable on completion, and so does one whose extent
  map cannot be read whole (an error, the walk's bound). A container
  that shares nothing keeps its class. Every other file system that may
  share blocks and does not copy on write (ReFS, network, FUSE,
  overlay, one not recognised) is `Unverified` or `Unsafe` already:
  unchanged.

## [0.6.1] - 2026-12-04

### Added

- Buffers: **`Arena::advise_huge`** (D-193): advises the whole 2 MiB
  pages of an arena at or past a byte `MADV_HUGEPAGE`, where huge pages
  are taken (Linux 6.1 or later, 4 KiB base pages, 2 MiB transparent huge
  pages); elsewhere it advises nothing and returns `false`.
- Buffers: **`BufPool::slots`, `Slots` and `Slot`** (D-185): a fixed set
  of aligned buffers, each behind a busy mark a thread claims with one
  compare-and-swap (`Slots::claim`, `claim_from`), with the pool's
  alignment and sensitivity in an arena of their own. A claimed `Slot` is
  its buffer until it drops, which wipes it (a sensitive pool's) and frees
  the slot with a new even mark (`Slots::mark`: even while free, odd while
  claimed, a new value per claim).
- Platform: **`Queue::perform_write` and `Queue::perform_flush`**, the
  inline `perform` of a write from memory the caller lends for the call
  only, and of a data flush (D-183). A queue that performs inline does the
  operation before returning, with the same checks, faults and result
  `perform` gives the same `IoOp`, and reports `Performed::Done` (the raw
  result) or `Performed::Refused` (refused before any I/O); `None` when it
  does not perform it, so the caller submits as before. The default
  performs neither, so every backend keeps working unchanged. The Linux and
  macOS inline queues and the simulator implement both.
- Platform: **`Platform::performs_inline`, `Platform::perform_write` and
  `Platform::perform_flush`** (D-184): the queue's borrowed-memory forms
  without a queue, on any thread, with the same checks, faults and results
  (there is no room to run out of); `None` exactly when the platform does
  not perform inline, which is fixed for its life. The default performs
  neither. Linux and macOS perform both on every tier; the simulator when
  `SimConfig::inline`.
- Simulator: **`World::set_lending` and `World::lent_performs`**, test
  support (D-191). With lending off, a queue performing at once declines
  `perform_write` and `perform_flush` and the platform does not perform
  inline, as a backend whose queues offer only `perform`: the engine then
  builds each operation. The engine's inline tests run every scenario
  that way too, so its fallback (a short single write, a refused one, a
  failed read) is tested.

- Platform: **digests of an operation's bytes, taken where it is
  performed** (D-180). `Queue::submit_digested` asks for a `Digest` (a
  function and a cut: its value over the bytes before the cut and over the
  rest) of the bytes an operation transfers; a backend that runs
  operations on worker threads applies it there, right after the
  transfer, and reports the `Digested` values beside the completion
  (`CompletionBuf::drain_digested`); one that does not reports none, and
  the caller digests the returned buffer itself. The default submits
  without one, so every backend keeps working unchanged. The Linux and
  macOS submit pool digests; inline, io_uring and Windows queues report
  none; the simulator digests at completion and can be told not to, or to
  report wrong values (`World::set_digests`, `set_digest_fault`).
- Format: **`crc32c_combine`**, the CRC-32C of two byte strings joined,
  from their CRCs and the second's length, without reading them again.
- Platform: **`Owner::Pool`**, a queue used by one thread whose operations
  run on the backend's worker threads where it has them, never inside the
  caller's own calls (D-178). The Linux and macOS backends give it the
  submit pool on either tier, never a ring; Windows and the simulator take
  it as `Owner::Thread`. `Owner` is `#[non_exhaustive]`, so the variant
  adds to the API without breaking it.
- Engine and facade: **`ScanOptions` and `scan_with`** on append and
  page regions: a scan of class `Background` (the default, what `scan`
  does: `background_io` pieces, each admitted while the device's commits
  are active) or `Read` (whole chunks, unpaced, for a scan its caller
  waits on, such as a recovery's: it competes with commits unpaced, so
  their latency may rise while it runs); another class is refused
  `NotWritten(InvalidOptions)` before any I/O. Since 0.6's pacing made
  every caller's scan a background call, a full-speed scan had no API.
  A caller's scan of either class holds its buffers under the pool's
  background cap, as a read stream does, so half of each buffer class
  stays for commits however long its visitor runs.

### Changed

- Harness: **G21 is gated at 80%** (V6f5, D-197): the export to a
  `FileSink` against each round's min(fio read, fio write), judged as G7
  and G20 are: PASS when the worse of the rounds' median ratio and the
  pooled ratio reaches 80%, NOT RESOLVABLE when only the median's
  interval does, FAIL otherwise; a G21 not measured fails. V6f's exit,
  at least 80% in five consecutive CI runs: 36 consecutive runs on V6s,
  V6t and V6f5, 81% to 108% (EPYC 7763, 9V45, 9V74, Xeon 6975P-C,
  8573C). The gates job also prints the report's anomalies, so a
  failure's cause is in the log.
- Platform: **an export's reads and writes share one submit pool** (V6s,
  D-195): on Linux and macOS, queues of `Owner::Pool` at the default pool
  size (`t3_pool_threads` 0) run on one pool for the whole process, one
  worker per CPU (at most 32), whichever platform they are on. Those are
  an export's stream and the writes of a `FileSink` or `StoreSink` on a
  RAM-backed device (D-178); the source store and the sink each have a
  platform, so they ran a pool each, twice the CPUs in workers. Sharing
  one, an export to a `FileSink` on CI's memory-backed device is 5 to
  7.6% faster (twelve runners, faster in 9 to 12 of 12 paired rounds; a
  pool each of half the CPUs gained 2 to 4.7%). Concurrent exports in one
  process share its workers too. Every other pooled queue (page batches,
  large reads, submitters) keeps its platform's own pool, so a store on a
  stalled device never holds another store's workers; a size given keeps
  the bulk queues on the platform's own pool too. A platform keeps the
  process's pool once it has one, and the pool stops with the last
  platform or queue holding it. A queue made in a child after `fork()`
  never takes a pool started before it (a `pthread_atfork` handler marks
  each fork); where the handler cannot be registered, nothing is shared.
- Engine: **a background call may keep 16 pieces in flight while commits
  are quiet** (V6r, D-194): `background_unpaced` now defaults to 16 (4 MiB
  of 256 KiB pieces), up from 8. An export's source stream and its sink's
  writes (8 each at their default depths) are pieces of one call, so 8
  left them waiting on each other; an export to a `FileSink` on CI's
  memory-backed device is 3 to 6.5% faster (twelve runners, faster in 8
  to 12 of 12 paired rounds; 32 gained nothing more). Parts with a depth
  of their own keep it (a `Background` scan 8, a read stream its
  `depth`), so they are unchanged; a background `Submitter` deeper than 8
  may now keep up to 16 pieces in flight, and a copy's fill piece below
  1 MiB (a `background_io` under 64 KiB) doubles. While commits are
  active pacing is unchanged (one piece per call, the auto-tuned budget
  at most `background_depth_max`, still 8); a commit arriving after a
  quiet spell may find up to 4 MiB of a call's pieces ahead of it rather
  than 2 MiB. Set `background_unpaced` to 8 for the old depth.
- Buffers: **bulk I/O buffers on transparent huge pages on Linux** (V6q,
  D-193). On Linux 6.1 or later with 4 KiB base pages and 2 MiB
  transparent huge pages, every arena of 2 MiB or more (a pool's, a
  store's write slots) is mapped 2 MiB-aligned, and a pool advises
  `MADV_HUGEPAGE` the whole 2 MiB pages from its first class of 64 KiB or
  more (a store's buffers of 64 KiB and up, an export's stream and sink
  buffers). The kernel backs them with huge pages when its THP mode is
  `madvise` (Ubuntu's default) or `always`, and with ordinary pages
  otherwise. A direct transfer through such a buffer is handled as one
  large folio rather than many small pages, and copies through it miss the
  TLB less: an export to a `FileSink` on CI's memory-backed device 1.1 to
  10% faster (six runners). Smaller classes, sensitive pools (locked in
  RAM) and a store's write slots are not advised (under THP `always` the
  alignment can still let the kernel give them huge pages); earlier
  kernels (6.1 fixed a huge page collapsing under a direct I/O) and other
  systems are unchanged. The bytes are the same. Costs: a first use in an
  advised page may fault in a whole zeroed 2 MiB page, after a compaction
  where THP defrag is `madvise`, and a 2 MiB page touched anywhere is
  resident whole, so resident memory of the bulk classes can grow to their
  mapped size sooner.
- Format: **CRC-32C 1.2 to 2.2 times as fast on x86-64 CPUs with AVX-512
  and VPCLMULQDQ** (V6p, D-192), for 512 bytes and longer: carry-less
  multiplication folding over four 512-bit registers, 256 bytes a step,
  reduced by the `crc32` instruction (locally 48 GB/s from memory and 87
  GB/s in cache, against 30 to 40). The CPU is detected at run time and
  the result is the same bit for bit; shorter data and other CPUs keep
  their paths as before. Built by Rust 1.89 or later (its intrinsics): the
  format crate's new build script sets the cfg `store_io_vpclmul` from the
  compiler's version, so the MSRV stays 1.85. On an export to a
  `FileSink`, whose span CRCs run on the export's thread on the io_uring
  tier, throughput rose 1.3 to 4% on six CI runners.
- Engine: **a durable write on an inline queue costs less** (V6g, D-183).
  A blocking write of one piece (`write_durable`, `write` and a dependent
  write) and a barrier's device flush (also the metadata slot's) go to the
  queue's borrowed-memory forms: no operation is built and the pool buffer
  is lent, not moved through the queue and back.
  The lanes are still held and marked busy for the call, so the watchdog
  sees a hung write or flush as before; the pool buffer and copy, the
  ticket, the barrier, slots and receipts are unchanged, and a refused,
  failed or short write settles exactly as before (refused: `Io`, not
  poisoned; failed or short: durability unknown, poisoned).
- Engine: **a one-piece page write and the barrier's flush take no lane
  on an inline platform** (V6h, D-184). The single-piece write of
  `write_durable`, `write` and `write_after`, and every barrier's device
  flush, go to the platform's borrowed-memory forms under a busy mark of
  their own (claimed with one compare-and-swap, odd from the claim, just
  before the write, until it is done), which the watchdog reads with the
  lanes' marks, so a hung write or flush stays visible (a flush reported
  as one). A write takes a lane as before when every such mark is busy or
  the platform performs nothing inline; appends and pumped writes keep
  their lanes. Such a write never waits for a lane.
- Engine: **a small direct write needs no pool buffer** (V6i, D-185). On
  an inline platform each direct write mark is a write slot's, with a
  buffer of its own (16 KiB, or the pool's smallest buffer if larger): a
  one-piece write that fits is staged there, so it takes and returns no
  pool buffer (four atomic operations on shared cache lines fewer). A
  larger piece takes a pool buffer under the slot's mark, as before. A
  read-only store has no slots. The slots cost one buffer per shared lane
  in memory (16 KiB each by default; locked in RAM for a sensitive pool,
  as `Slots::protection` reports). Measured with a
  probe on CI's Xeon 6975P-C, paired rounds against G1's raw write
  (null_blk): 0.34 us over raw, against 0.375 with a pool buffer.

- Platform: **on Linux a write with no flags goes through `pwrite(2)`,
  every read through `pread(2)`** (V6j, D-186), not `pwritev2(2)` or
  `preadv2(2)` of one buffer: 120 to 180 ns less a 4 KiB O_DIRECT write on
  CI's EPYC runners, 55 ns on its Xeon 6975P-C. A `RWF_DSYNC` write still
  goes through `pwritev2(2)`.

- Engine and platform: **a commit reads the fine clock only when its
  activity mark is due** (V6l, D-188). Each commit-class barrier read the
  platform's fine clock to mark its device group's commits active, though
  the mark is stored at most once a millisecond. `Platform::coarse_clock`
  (new, defaulted to `None`; Linux: `CLOCK_MONOTONIC_COARSE`, 3 to 6 ns
  against 20 to 33 ns on CI's runners) now tells a store that did not ask
  for auto-tuning that its mark is not yet due, and the commit reads no
  fine clock. A mark may be stored up to one scheduler tick later than
  before; a store whose `commit_quiet` is under 100 ms, or that shares a
  scope with a store of unknown device, reads the fine clock at every
  commit, as before. Measured on CI, paired against the same store
  without it: 16 to 94 ns less a QD1 4 KiB durable write in 16 of 18
  rounds (Xeon 8370C, EPYC 7763, 9V45, 9V74).

- Engine: **`FileSink` syncs its region files in batches** (V6n, D-190).
  Each region's file was flushed and its directory synced at its
  `end_region`: a device cache flush and a journal commit per region,
  though a directory is restorable only once `finish` wrote
  `regions.info`. The files of the regions ended now wait, open, until
  `FileSinkOptions::sync_batch` of them do (new; 0, the default: 32; at
  most 256, each waiting file holding a descriptor) and at `finish`;
  then each is flushed and the directory synced once, and a failed sync
  fails the call that made it. `regions.info` is still written only
  after every data file and its name are durable, and a region still
  counts as exported (in the export's report) only once durable, so a
  failed export's report may count fewer regions than before; it stands
  at the first region not yet durable, at its whole length once the sink
  ended it. `sync_batch` 1 syncs each region at its end, as before. Measured on CI (G21's export,
  paired against `sync_batch` 1): 1.3 to 4.2% faster on six runners; on a
  virtual disk whose flushes reach real storage, 1.3 to 2.4 times as
  fast.

- Engine: **`StoreSink` keeps its writes in flight together** (V6f3,
  D-182). A restore straight into a store wrote one piece at a time: each
  chunk copied into the region's fill piece, then the piece admitted,
  written and waited for on the export's thread. It now writes through a
  queue of its own, up to 8 writes in flight, a whole chunk from its own
  buffer when it is aligned (no copy), each write admitted by the call's
  pace as before and at most its piece. Each region is still written in
  full, flushed and verified before its header, as before. A write that
  fails after submission poisons the new store before anything else is
  written to it; a lone write refused for want of space is `NoSpace`, the
  store not poisoned. On CI's memory-backed device `StoreSink` now
  restores as fast as `FileSink` exports (2962 to 5026 MB/s, within 2%
  of it on three runners), where it ran at 70% to 75% of it.
- Engine: **`FileSink` takes its span CRCs where the bytes are written**
  (V6f2c, D-180). A write from a chunk's own buffer asks its queue for its
  CRC-32C, cut where its 1 MiB span ends: on the submit pool the worker
  that wrote it takes it, off the export's thread; elsewhere the sink takes
  it from the returned buffer. A staged write's CRC is still taken from
  the chunks' own bytes as they are copied (never from the copy, so a bad
  copy still fails the import's check). The parts are joined in file order
  as the writes complete, each checked to start where the last ended; a
  region whose parts do not cover it exactly fails. `regions.info` is the
  same, byte for byte. The sink's piece is now at most 1 MiB, so a write
  crosses at most one span's end.
- Engine: **on a RAM-backed device, an export's reads and its
  `FileSink`'s writes run on the platform's worker threads** (V6f2b,
  D-178): the export stream's queue (its source device RAM-backed) and
  `FileSink`'s (its target's) are `Owner::Pool`, which changes the Linux
  io_uring tier only (the synchronous tier and macOS pooled these queues
  already). There a read or write completes inside its submit, so one
  thread had paid every copy in turn; on the pool they overlap. A real
  device keeps its ring, its whole depth in flight from one thread. On
  CI's memory-backed device the export to `FileSink` went from 51 to 60%
  of fio reading and writing at once (its lower side) to 75 to 88% on
  three EPYC 9V74 runners; a Xeon 8573C runner, where the export was
  already at 80%, stayed there. Such a pooled export stream keeps its
  depth (D-177's one-at-a-time rule is for a stream's own ring), and the
  pool's size (`t3_pool_threads`) bounds it. A read stream outside an
  export, and `StoreSink`, keep their queues.
- Engine: **a read stream reads one at a time when its reads complete
  inline** (D-177). It keeps up to its depth of reads in flight, but once
  each of its last `depth` reads completed by the first reap after its own
  submit (a memory-backed device, say) it reads one at a time, reusing one
  buffer hot in cache; the first read that does not complete so (any real
  device's) gives it its whole depth again from its next call.
  On CI's memory-backed device the read stream (8 deep, 8 lent) ran at 84
  to 96% of fio's synchronous read by CPU type (an EPYC 9V74 and a Xeon
  6973P-C the lowest); a stream made 1 deep ran at 99 to 100%.
- CI: the gates job prints the runner's CPU.
- Engine: **`FileSink` writes whole chunks from their own buffers**, with
  no staging copy (V6f2a, D-175: on CI's memory-backed device the copy was
  about 15% of an export's time). A chunk is written as it is when nothing
  is staged before it (or the stage ends on a block), its bytes start at
  its buffer's start, its length is whole blocks and at most the call's
  piece, its buffer is aligned for the target's direct I/O, and the stream
  can spare it (counting every chunk it has lent, the sink's and its
  caller's, it keeps one to deliver); anything else (a slot's object, or a
  chunk the stream cannot spare) is staged as before, never waited for.
  `FileSink` now implements `settle`: it waits until one of those writes
  completes. A chunk whose write's queue is lost (a failed wait) leaves its
  buffer with that queue, and when the sink drops its stream counts it no
  longer lent: a failing target can lower the source store's background
  buffer cap by the buffers its lost writes held. The report still counts
  only bytes the sink wrote; a region's tail of whole blocks is now
  written as it arrives, not at `end_region`.
- Harness: **G7 gates a `Read`-class scan** (`scan_with`), with the
  default `Background` scan's figure published beside it, as G20 does for
  read streams. The `Background` scan (256 KiB pieces, 2 MiB in flight)
  has run at 82 to 98% of fio's best on CI since 0.6's pacing, below 85% in
  2 of the last 11 runs, and at about half of fio's QD8 read on the dev
  box's NVMe, which 2 MiB in flight does not fill; the old rule's spread
  band reported that half as NOT RESOLVABLE.

- Harness: **G7 and G20 are judged on paired rounds**, as G1 and G3 are:
  10 alternated rounds, store-io first in half of them, each round's
  store-io rate over fio's best sequential read in that round; PASS when
  the worse of the rounds' median ratio and the pooled ratio (the
  medians') reaches the gate, NOT RESOLVABLE when only the median's
  interval (2nd smallest to 2nd largest of 10, about 98%) does, FAIL
  otherwise. A PASS still needs the pooled ratio; pairing moves the line
  between NOT RESOLVABLE and FAIL, which the old rule drew at the
  baseline's spread across three unpaired runs a side, so judging the
  runner's drift as well as store-io: G20 failed at 84% on 0.6.0's dev CI
  run, on code whose main run passed at 94%, and a separate run of the
  same read stream in 6 paired rounds on CI's memory-backed device read
  94 to 100% of fio in each. The rows publish the ratio, its interval and
  the pooled ratio beside both sides' medians, and the gates job prints
  G7's, G20's and G21's rounds.
- Harness: **G21's baselines by fio's own clock, in paired rounds**
  (V6f's first step). fio's write rate counts its end fsync: the write
  side's run time runs to the fsync's end (G21's shape, direct, 2 s
  measured: 2004 ms without `--end_fsync`, 2014 ms with it, fio 3.36; the
  fsync costs little direct), so the "writer with its end fsync counted"
  figure, taken from fio's wall time and differing from fio's own rate
  mostly by fio's start and exit, is gone, and min(fio read, fio write) is
  that baseline too. fio writing a
  fresh file alone is fio's own rate for one run: the difference of a
  whole run's and a 1 MiB run's wall times reached zero on a fast device
  and published 1.07e12 MB/s on one CI run. The export alternates with
  fio in 10 rounds, judged on each round's ratio to the lower side, as G7
  and G20 are; the `StoreSink` export and the fresh-file write run after
  the rounds and the last export's check, so the fresh file's removal
  never comes just before a timed export and a published figure's failure
  (noted) never leaves the gated one unchecked. G21 was reported until
  V6f5 gated it at 80% (above); an integrity failure in it fails the run
  as before.
- CI: the Windows test jobs' limit is 60 minutes (the 1.85 job's three
  test passes take 12 to 15 minutes each since V6; 45 cut one short at
  the third, every test that ran passing); the other legs keep 45.

### Fixed

- Harness: **a caller-batch point's warm-up leaves room to measure**
  (D-197): on a target with room for a known number of operations (an
  append region, fsys's journal cap) the warm-up ends at its time or at
  half of them, noted on the point. At N 100 and 1000 of 4096 B a commit
  appends 0.39 and 3.9 MiB into a region of at most 2 GiB, which a device
  writing above 7.2 GB/s filled within the 0.3 s warm-up, leaving no
  measured commit: G16 failed once that way on a CI runner (EPYC 9V45).
- Engine: a region's data area past its bytes, restored by an import or a
  `StoreSink` from a stream whose length is not a multiple of 8, held the
  keyed pattern shifted by that remainder rather than the format's own
  pattern at those offsets. Nothing reads those bytes as data; they are
  now the format's pattern, whichever restored them.

## [0.6.0] - 2026-11-20

Several devices, background pacing, read streams, and export and import. The container format is unchanged: a store made by 0.5 opens with 0.6. Release notes: `docs/release/v0.6.0.md`.

### Added

- Simulator: **`SimPlatform::fork`**, test support: a deep copy of a
  world (its files, cached writes, faults, clock, trace and random state,
  so it goes on exactly as the world would) under a fresh world id, with
  no probe set; it panics while any file, directory, lock or queue of the
  world is open (`World::live_handles` counts them). The engine's power-cut
  sweeps of import, `StoreSink` and `FileSink` build their fixture once and
  fork it for each cut, spread over up to four threads: every cut is still
  tested, in about a quarter of the time.
- Engine and facade: **`StoreSink`, an export restored straight into a
  new store**: `StoreSink::create(platform, dir, opts)`
  (the facade's `store_sink(to, opts)`) takes the target directory as an
  import does (made if missing, its copy lock held until the sink drops,
  a store already there refused `AlreadyExists`, a crashed copy's or
  import's temporary removed), and `store.export(&mut sink)` restores
  into it with no files between: at `begin` the header checked and the
  free space against its total (`NoSpace`, nothing written), then each
  region recreated with its attributes and its bytes written once as its
  provisioning's fill, an append region's pattern past its durable length,
  a slot by one commit (an empty one kept committed); at `finish` the
  store flushed, closed and renamed into place by a rename that never
  replaces. Import and `StoreSink` restore a region through the same code.
  What the sink is pushed is checked as `FileSink` checks it, every
  refusal or failure sticky (nothing renamed). Each fill piece is filled
  in place from the chunks, in whole blocks of the new store, admitted by
  the export's call and completed before the call that filled it
  returns: one call with the export's reads, paced or not, on the same
  device or another; a piece sized while commits were quiet goes out in
  paced pieces once they are active. `StoreSink::restored` lists each
  region as exported (an append region's `durable_len` is its restored
  writer's `resume_at`), and `StoreSink::header` keeps the export's header
  and its volume facts (what the export left out). With a reference sink
  (`FileSink`, `StoreSink`), an export's report counts only bytes the sink
  wrote, whatever stopped it, and never past a failed chunk's start.

- Engine and facade: **import, and `FileSource`**:
  `import(platform, dir, source, ImportOptions)` (the facade's
  `import(source, to, opts)`) builds a new store from an export pulled
  through an `ImportSource`: in the target directory under the copy lock,
  a crashed copy's or import's temporary removed first, the free space
  checked against the header's total before anything is written, each
  region recreated with its name, kind, data size, cap, tag, generation,
  fill pattern and key, its bytes written once as its provisioning's fill
  (an append region exported with a durable length filled with its pattern
  past it, and restored unpositioned: its durable length is in the
  report), a slot by one commit; then flushed, closed and renamed into
  place by a rename that never replaces. The source is untrusted: its
  header's block size and region count, each region's info
  (`RegionInfo::validate`, each name once, the sizes within the header's
  total), its bytes exactly each region's stream length, and exactly the
  regions its header counts; any refusal renames nothing
  (`ImportError` holds how far it got). `FileSource` (the facade's
  `file_source(dir, opts)`) reads back a `FileSink`'s directory:
  `regions.info` checked whole against its CRC-32C first, every data file
  exactly its region's length, each 1 MiB span checked against its
  CRC-32C before its bytes are handed out; anything else is
  `Corruption(Metadata)`. `ExportHeader::to_bytes`/`from_bytes` and
  `RegionInfo::to_bytes`/`from_bytes` carry an export in a caller's own
  framing (format `exportinfo`'s header, lists and region records).
- Engine and facade: **`FileSink`, an export written to a directory**:
  `FileSink::create` (the facade's `file_sink(dir, opts)`) takes an existing, empty directory and writes one data file per
  region (`region-00000.data`, named by its index, never by the region's
  name), each exactly its region's stream length, and a `regions.info`
  record (`REGIONS_INFO`, format `exportinfo`: the header, the volume's
  facts, every region's attributes and a CRC-32C of each 1 MiB span of
  each file). The directory is restorable only once the export returned
  `Ok`: `regions.info` is created empty at `begin` and written, flushed
  and its directory synced only at `finish`. What the sink is pushed is
  checked (the calls in order, each region's info by
  `RegionInfo::validate` and its name once, each chunk at the region's
  next byte, each region's length whole, the sizes within the header's
  total, exactly `region_count` regions, enough free space at `begin`),
  and any refusal or failure is sticky. Its writes are direct, up to
  eight in flight together, each paced by the export's
  own call on the target's device group and its writes in flight reaped by
  any wait of the call; each region's file is allocated to its length
  before its writes (a device without the room fails at the region's
  start), then all its writes completed, the file cut to its length,
  flushed and its directory synced at its `end_region`. What it reports
  written is only how far its completed writes reach without a gap. A
  failed sink write is the export's, with the report clamped to the region
  and offset where that write began, every write before it done and none
  after it counted, even through a caller's wrapper that swallowed the
  error; and an export whose `FileSink` never finished is not complete.
- Harness: **G21**, `Store::export` to a `FileSink` on the same device,
  reported (gated at 80% from a later 0.6 step): against fio's writer
  with its end fsync counted while fio reads one file and writes another
  there at once (QD8, 1 MiB), and beside it against the lower of fio's
  read and write rates and fio writing a fresh file alone; a store of 34
  regions (256 MiB), the export and fio alternated three times, medians;
  the last export read back through a `FileSource` and every word
  checked. A `StoreSink` export's rate is published beside it.
- Engine: **export through a caller's sink**:
  `Store::export(sink)` and `Store::export_with(sink, ExportOptions {
  regions, depth, accept_stale_pages })` push the store's regions, in the
  store's order, to an `ExportSink`: `begin` with an `ExportHeader` (the
  region count, the block size, the volume's facts, whether the store was
  writable, the stream's `lend`, and an upper bound on what a restore
  takes), then per region `region` with its `RegionInfo`, its bytes as
  owned `Chunk`s through `data`, and `end_region`, then `finish`. Export
  shares `copy_store`'s plan, so every refusal and volume fact is decided
  before the sink is called; sizes are fixed there (a region grown since
  is exported at its planned size). A positioned append region exports
  its durable prefix, an unpositioned one its whole data area as read, a
  page region its data area as read, a slot its object; with
  `accept_stale_pages` a region of a stale page is exported in full, by
  container offset, from a read-only open only (a writable open refuses
  it, and a possibly superseded region, `InvalidOptions`). A region
  recycled or released since the plan fails the export, as does a media
  error (a backup never has a silent hole). The bytes come from one
  background read stream, paced by the export's own call; a sink holding
  every lent chunk is asked to `settle` once, then the export fails
  `TooManyInFlight`. A failed export returns an `ExportError` with the
  sink's own `SinkError`, if it was the sink's, and an `ExportReport` of
  how far it got: the offset counts only bytes the sink accepted, a
  region counts once `end_region` returned `Ok`, and the export is
  `complete` only once `finish` did. `RegionInfo::validate` checks an
  info as untrusted input for a restore. The facade exports the types.
- Engine: **read streams**: `AppendRegion::read_stream`
  and `PageRegion::read_stream` (`read_stream_with` taking
  `StreamOptions`) return a `ReadStream`, an iterator of owned `Chunk`s
  in offset order over any byte range (an append region's clamped to its
  durable prefix as of the call, and refused `NotPositioned` after a
  reopen until `resume_at`). A stream reads on a queue of its own,
  so it holds no lane a commit needs and the caller may use the store
  between chunks; it is not `Send`, its chunks are. A range the device
  cannot read is an exact `Corruption { MediaError, range }` item and the
  stream goes on. It holds no pass on its region: a recycle or release
  never waits on it and ends it (`StaleGeneration`, `NotReady`), its gate
  checked before each read and again before anything of a completed read
  is delivered, so no chunk holds bytes of a newer generation. A
  `Background` stream (the default) reads `background_io` pieces, paced
  while commits are active; a `Read` stream reads `max_io` requests,
  unpaced. A stream takes `depth + lend + 1` buffers under the pool's
  background cap (half of each class) when it is made; a `next()` with
  every lent chunk held returns `NotWritten(TooManyInFlight)`. `cancel`
  and drop wait for the reads in flight. The facade exports `ReadStream`,
  `Chunk` and `StreamOptions`.
- Engine: **prefetch**: `Store::prefetch(ranges, opts)` streams
  several ranges of the store's regions on one queue, in the order given,
  each in offset order (`Chunk::range` is its index in
  `ranges`; overlapping ranges are read twice). A range is made by
  `stream_range` on an append or page region, checked then as
  `read_stream` checks it; a range of another store or open is refused
  `NotWritten(ForeignPosition)`, and each region's gate is checked again
  at the call and as each of its reads is delivered. The facade exports
  `StreamRange`.
- Harness: **G20**, a `Read`-class read stream over a 256 MiB region at
  least 90% of fio's best sequential read on the same file system (G7's
  rule: the stream and fio's QD8 1 MiB read alternated three times each,
  medians compared within the measured spread; fio's best is its QD8
  and QD1 reads in each alternated round, the better of the two), every
  chunk's place and stamps
  checked; a `Background` stream's figure published beside it (its wrong
  bytes would fail the point, a refusal is only noted). The gates job
  requires its row.
  On the dev box (Windows, NVMe): 2,586 MB/s against fio's 2,543 (102%).
- Engine: **device pacing joins every store**: each store,
  read-only ones included, joins its device's group when it opens (by its
  device's identity, btrfs's member disks or the file system's device;
  a store whose device cannot be named is paced by every commit of its
  process; a tmpfs store is never paced). Every barrier, and on a
  power-safe store every durable write, marks the device's commits active
  (one clock read and a compare; a store at most once a millisecond).
  `Store::commit_hold` keeps them active while it lives; `Store::qos`
  reports the device's pacing (`QosReport`). Only a commit-class barrier
  marks activity (a flush thread's batch is commit-class if any request
  in it is). The background `Submitter`, `copy_store` and a caller's
  scans (below) are paced.
- Engine: **a background `Submitter`**
  (`SubmitterConfig::default().with_class(IoClass::Background)`): its
  reads and writes go out in `background_io` pieces, each admitted by its
  device's pacing. While commits are active it has one piece in flight;
  while they are quiet, up to `background_unpaced`. An operation whose
  first piece is refused returns `NotWritten(Paced)` with its buffer,
  nothing reserved: reap and retry. A later piece pacing holds back waits
  inside the submitter, oldest first, and goes out at a later `reap`,
  `wait` or drop, never dropped (`in_flight` counts its operation).
  Its barriers and durable writes never mark commits active; its
  `take_buf` holds at most half of each buffer class (`PoolExhausted`,
  never waiting). `SubmitterConfig::class` (default `Commit`); a
  `Read`-class submitter's writes count as commits.
- Engine: **a caller's scan is paced** (`AppendRegion::scan`,
  `PageRegion::scan`): background I/O of its own, read in `background_io`
  pieces, each admitted by its device's pacing before it is submitted
  (one in flight while commits are active, up to `background_unpaced`
  while they are quiet), into buffers under the pool's background cap
  (with fewer, the scan runs shallower). A read the pacing refuses first
  waits for the scan's own reads, and is never reported `QueueFull`; a
  bad range's bisection is paced too. A read's own search for its bad
  sectors is unchanged.
- Engine: **`copy_store` is paced**, its reads and its target alike. Its
  reader is a piece of the same call: on the target's device it shares
  the target's pacing (one piece in flight between the two while commits
  are active), else it is paced by the source's device; it never blocks
  on a full feed with reads in flight. The copy creates, fills and
  closes its target as background I/O. It joins its device's group before its
  first metadata write, and every write to it (metadata, fills, a stale
  page's full copy) goes out in `background_io` pieces, each admitted by
  the device's pacing before it is submitted, its buffer under the pool's
  background cap (a stale page's full copy through the region's own write
  path, one I/O per piece). The exception is the fill of a recreated
  region's data, one write at a time as in v0.5: while commits are quiet
  each of its writes is `background_unpaced` pieces long, at most 1 MiB
  and the store's largest I/O (D-156), so a quiet copy runs as fast as
  v0.5's (in 256 KiB pieces it ran 40% slower;
  `harness/examples/copy_cost.rs` measures it). Its flushes and durable writes never mark
  commits active. On a power-safe store every durable metadata write (a
  slot commit, provisioning, a clean close) now marks them active, as a
  flushing store's metadata flushes already did. A caller's own
  provisioning is unchanged.
- Options: `StoreOptions::background_io` (256 KiB), `background_unpaced`
  (8), `background_pacing` (on), `commit_quiet` (5 s),
  `background_autotune` (off) and `background_depth_max` (8), checked at
  `create`, `open` and `open_readonly` (`NotWritten(InvalidOptions)`
  otherwise). Fields added to a public struct: literal constructors must
  add them (`..StoreOptions::default()` keeps working).
- Engine: **opt-in auto-tuning** of a device's background budget
  (`StoreOptions::background_autotune`, D-146, D-158). The
  default is unchanged: while commits are active a background call keeps
  one piece in flight. With it on (every store of the device asking),
  the pieces the device group admits beyond each call's own one follow
  windows of commit latency (200 commits, or 2 s with at least 50), each
  compared with a window run at that floor in the same conditions: up by
  one after three windows within 1.25x of the latest floor window's p99,
  halved at once on one over 1.4x, the floor measured again every eighth
  window and after a slow one, up to `background_depth_max` and never
  above `background_unpaced`. Commits may then run at up to 1.4x the
  floor's own latency (documented; G19 gates the default). The samples:
  a commit leading its flush, from its entry (through a flush thread,
  from its earliest arrival; for `write_durable`, `append_durable`, a
  batch's `commit` and a `WriteMode::Durable` write of a `Submitter` not
  of `IoClass::Background`, from before its write, so the write's
  queueing is in it, a `Submitter`'s leaving out the time its caller
  spent between its calls) to the flush's completion; a flush a
  background barrier leads while a commit waits, from that commit's
  entry; a power-safe store's blocking `dsync` commit writes. A window
  closes at a background admission, never on the commit path; samples
  taken while the background was quiet are dropped. With it off, the
  default, it costs one load per flush. `QosReport` gains `autotune`, `depth_max`, the live
  `budget`, `tuned_budget` and the latest floor and other window p99s.
- Platform: **`Platform::clock`**, a shareable handle to the
  `monotonic_ns` clock. **Breaking for outside implementers of
  `Platform`**: a required method.
- Facade: `IoClass`, `CommitHold` and `QosReport` re-exported.
- Core: **`IoClass`** (`Commit`, `Read`, `Background`) and
  `NotWrittenCause::Paced`, the vocabulary of v0.6's device pacing (used
  from a later change). `FsFacts::device` (the device the file system
  reports, in `FileIdentity::volume`'s encoding) and
  `DeviceFacts::members` (btrfs's member disks on Linux, read from its
  `BTRFS_IOC_FS_INFO` fsid and sysfs), filled by every probe. Both are
  fields added to public structs: literal constructors must add them
  (`..Default::default()` keeps working).
- Platform: **`Platform::monotonic_ns`**, a fine monotonic clock allowed on
  the I/O path (Linux `CLOCK_MONOTONIC`, macOS `CLOCK_UPTIME_RAW`, Windows
  `QueryPerformanceCounter`; the simulator's world clock, now kept in
  nanoseconds, with `World::advance_clock_ns` and `World::clock_ns`).
  **Breaking for outside implementers of `Platform`**: `monotonic_ns` is a
  required method. Also `Platform::identity_scope` (0, the
  simulator's world id, so simulated worlds never share a device).
- Buffers: **`BufPool::take_capped`**, for background work: never more than
  half of a size class's buffers held at once, so background work cannot
  leave commits without buffers; `BufPool::background_holdings`.
- Conformance: both clocks never go back, on one thread or two; the probe's
  device is the file's volume.
- CI: the **multi-device** job (four `null_blk` devices, ext4, one store
  each) runs the new `tests/multi_dev.rs` (set barriers, a pointer across
  devices, ditto and concurrent callers on real devices) and the
  harness's new `multi-gates` command, whose gate G18 checks a set
  barrier over the devices within 2 us + 3% of the raw parallel barrier
  (sleeping helper threads woken in turn and the caller, each making one
  store's own barrier), one flush per device per call, in parallel; the slowest lone
  barrier, the parallel barrier with spinning helpers and one thread wake
  are published beside it. The job fails unless G18's row is a PASS (or
  NOT RESOLVABLE). In the `gates` table G18 reads NOT RUN without
  `--devices`.
- CI: **G17** (exit criterion 1) in the multi-device job and the harness's
  `multi-gates`: summed sequential write over 1, 2 and 4 stores, one per
  `null_blk` device, each its own `Submitter` appending 1 MiB 8 deep, all
  started together, against fio's QD8 sequential write on the same
  devices together (one job per device, group reporting; store-io's
  bytes summed over its longest window, as fio's group sums them); three
  alternated runs per N, each N's median at least 90% of fio's, labelled
  with the CPU count; directories sharing a device are refused (on
  Unix). The job installs fio
  and fails unless G17's row is a PASS (or NOT RESOLVABLE). First runs, 4
  vCPUs: 98-110% of fio at every N (four devices: 13.3-15.5 GB/s).
- CI: the **g19** job and the harness's `g19` command (`--g19-dir`): a
  commit's QD1 4 KiB durable-write p99 beside one background `Submitter`
  on another store of the same device, 12 rounds of (idle, loaded, idle),
  must stay within 2x idle while the writer keeps at least half the paced
  shape's rate alone, and the same rounds with `background_pacing(false)`
  on both stores must exceed 2x (the negative control); published beside
  it, never gated, the same rounds with `background_autotune` on both
  stores (G19t: its tuned budget after each loaded phase, its loaded
  commit p99 and ratio beside the default's). Its variants, in a
  second leg of the job, all paced: G19s, 60 commits one every 7 s (beyond
  `commit_quiet`) under a `CommitHold`, which must keep commits active
  before each, at least 57 within 2x idle; G19b, the writer checkpointing
  with a `barrier_all` every 8 MiB, its rounds within 2x; G19l, 3 minutes
  of continuous background with commits, its p99 and every 15 s window's
  within 2x and the writer at G19's rate floor. Its device is made
  and calibrated by `harness/scripts/g19_device.sh`: `null_blk` at depth 1
  behind a FIFO `mq-deadline` queue, `dm-delay` holding flushes at least
  4 kernel ticks (4 ms on CI),
  its request time chosen with fio so that a 256 KiB writer at depth 1
  costs a commit at most 1.5x and at depth 8 at least 3x. The job fails
  unless each of its gated rows is a PASS (G19t is published: REPORTED). First runs: paced 1.39x and 1.46x, pacing
  off 2.80x and 3.17x.
- Harness: G1's and G3's rows publish the clock read each commit barrier
  now makes (it marks the device's commits active for pacing): the
  platform's own clock timed per read, named (on Linux with its clock
  source and whether it can be read through the vDSO), and flagged as
  likely a system call per commit when a read costs over 100 ns.
- CI: every apt call goes through `dev/tools/apt-install.sh`, which bounds
  and retries it, so a stalled mirror or a held dpkg lock fails its step in
  minutes, saying which call stalled.
- Engine: **`StoreSet`** (API-09's `barrier_set`): stores on
  several devices made durable together. `barrier` and `barrier_each`
  flush each store at most once per call, in parallel (the calling thread
  flushes one store, the others' flush threads the rest), answer each
  ticket by its store's kind (no flush for a power-safe store unless a
  region forces data sync), and keep a store's failure its own; a hung
  handed-off store is released by its poison. Having flushed its own
  store, the calling thread yields for the others' answers about as long
  as its own flush took (at most 200 us; D-155) before it sleeps: 32
  yields take 11 to 28 us depending on the processor, and on CI's Xeon
  runners 14 to 23 calls in 100 slept after them (a wake each, and eight
  misses in a row put every call to sleep for the next 256: the G18
  failure, 90 us against 65). With the time budget at most 1 call in 100
  slept on each of 8 runners (four processor models), and the set's p50
  was no worse on any. `append_after` and
  `write_after` on the set, and the `Submitter`'s `append_after_in` and
  `write_after_in`, check dependencies on any store of the set.
  `distinct(i, j)` reads two stores' device identities afresh. `ditto`
  and `ditto_pages` (API-10) write one copy per store, refused before any
  write (`NotWritten(SameDevice)`, a new cause) unless every pair is on
  devices known to be distinct.
- Linux: a device identity read no longer re-reads whether the machine is
  a guest (read once per process): about 0.3 ms instead of 0.6.
- Windows: a device identity read takes about 0.2 ms instead of several:
  the network check reads the drive type from the file's own volume (no
  walk of the path for its mount root), the firmware's guest check is read
  once per process, and a disk's NVMe controller is asked again only when
  its descriptor changes (which disks a volume lies on is still read every
  time). The facade
  exports `StoreSet`, `SetStats` and `MAX_SET_STORES`.
- Simulator: **devices** (`SimConfig::with_device`, `World::place`,
  `set_device_evidence`), each with its own kind, evidence and volume
  number; `World::crash_device(d, mode)` loses one device (its cached
  writes meet the mode's fates; its file and directory handles fail). A
  flush now makes only its own file's cached writes durable
  (`SimConfig::share_flushes`: every file's on the same device), so a
  store relying on another file's flush is caught. `TraceEvent::Read`
  carries the read's length (`len`, not part of `trace_hash`, so recorded
  hashes are unchanged): a field added to a public variant, so exhaustive
  patterns must add it (`..` keeps working). `World::hold_reaps(n)`: the
  next `n` `Queue::reap` calls, over every queue, complete nothing
  (`Queue::wait` is unaffected), so a test can look while an operation is
  still in flight.
- Engine: **dependent writes** (API-09's `write_after`):
  `AppendRegion::append_after(&deps, bytes)`,
  `PageRegion::write_after(&deps, pos, bytes)`, and the `Submitter`'s
  `append_after` and `write_after`. A write that points at durable bytes
  names their receipts; holding them is the durability guarantee, and two
  things are checked before anything is reserved: a receipt of an append
  region must be a prefix receipt (`NotWritten(NotPrefix)`, whichever
  store it is from: receipts now carry their region's kind), and a
  receipt of the same store must name a live generation of its region
  (`StaleGeneration` for one recycled since, `NotReady` for one released;
  a receipt of an earlier open is refused until its region is resumed,
  `NotPositioned`, once any open since resumed it below the receipt's
  end, and after an open of the store this process did not see, such as
  another process's). Each dependency's region is held against
  recycle and release from when the write holds its lane (a `Submitter`'s:
  once its own checks pass) until its space is reserved (a page write:
  until its issue), never during the I/O, so no lock spans devices.
  `NotWrittenCause::NotPrefix` is new, and so is
  `observe::Counter::Dependencies`, counting the receipts of dependent
  writes. **Breaking for exhaustive matches on `Counter`** (which is not
  `non_exhaustive`): `COUNTERS` is 10.
- Probe: **device identity** (`DeviceFacts::identity`, the
  first step of v0.6's multi-device layer). Every physical device a
  store's bytes may live on, each with the identifiers it reports: Linux
  every whole disk under the file system (each leaf of a dm, md or LVM
  stack; a loop device's backing file followed to its own device), with
  the namespace's `wwid` and the controller's serial and subsystem NQN
  from sysfs; Windows every disk of the volume with its descriptor serial
  and, for NVMe, the controller's serial and NQN from Identify Controller;
  macOS the physical device's IOKit registry path.
  `DeviceIdentity::distinct` errs one way only: both identities must be
  complete, and any shared node or name makes them one device (two
  namespaces of one controller share its serial; two paths to one LUN
  share its WWID). An identity is complete only for disks the probe sees
  whole, on bare metal: a local NVMe disk with its controller named, a
  USB disk with its bridge named (the LUNs of one enclosure are one
  device), a SATA disk, on ext4 with its journal inside, XFS with no log
  or realtime device elsewhere, or a raw device, and no member hidden
  from the walk (bcache's cache device) (Linux); a volume whose disks
  are all NVMe with the controller named or SATA, found from the file's
  own handle, on a machine whose SMBIOS positively describes physical
  hardware and whose CPUID shows no hypervisor or Hyper-V with this
  machine as its root partition (Windows); a built-in device by the probe's own built-in
  test (macOS). Anything else (a virtual machine's disks, a SCSI or SAS
  disk that may be a RAID's logical drive, an unknown bus, memory
  devices, cloud volumes such as EBS, loop devices, pools, remote
  targets, network, anonymous-device and other file systems) is
  incomplete, never distinct. Read without privilege and without a
  flush. Residual, documented: a RAID controller presenting its volumes
  as plain SATA or USB disks is not recognised; a Windows guest running
  its own Hyper-V (VBS, the Hyper-V role, WSL2) under a hypervisor other
  than Hyper-V (VMware, KVM, Xen, VirtualBox, ...) reads as Hyper-V's
  root partition by CPUID, and if its SMBIOS also reads as physical it
  is not recognised either; Windows on Arm has SMBIOS as its only guest
  signal.
  **Breaking for implementers and literal constructors:**
  `Platform` gains three required methods (`device_identity`,
  `file_identity`, `path_identity`), implemented on every backend and the
  simulator; `DeviceFacts` gains a public field.
- Engine: **a writable open flushes its directory before its first write.**
  A copy that renamed its target into place and stopped before its own
  directory flush (a crash, or the flush failing) left a name a power cut
  could take back; a writer opening the copy meanwhile acknowledged writes
  that would then vanish with the name (the next copy deleting the file as
  a leftover). One directory flush per writable open (a full flush on
  macOS, as the probe's own check already makes; elsewhere a directory
  `fsync` or `FlushFileBuffers`); its failure is `DurabilityUnknown`, with
  nothing written. **A writable open is now refused**
  (`Unsupported { DirectoryFlush }`) on a file system that cannot flush a
  directory, as directory-mode changes already were; read-only opens are
  unaffected.
- Engine: **a writable open checks that the path still names the file it
  locked**. A container renamed over the path between the
  open and the lock (the copy-and-swap of v0.6) would otherwise leave the
  writer owning a file no path names, acknowledging writes no later open
  can see. On a mismatch the open is retried once onto the file the path
  names now, then refused `Locked`. A reader keeps the file it opened.
  Windows file ids fall back to the 64-bit file index on file systems
  without 128-bit ids (FAT, exFAT, some network servers), so a missing
  128-bit id does not refuse a store there; an id of 0 or -1 (which some
  servers report for every file) identifies nothing, and a writable open there fails (`Io`), as does any
  other error reading the identity. The conformance suite gains "file
  identity follows the file, and one directory is one device", and the
  probe fuzz targets fuzz the identity parsers. The simulator's
  `FaultPlan::rename_before_lock` makes the race; two tests and 46
  mutation entries (identity rules on Linux, Windows and macOS, the open
  check) cover it. The Windows probe's other disk facts (write cache,
  FUA, NVMe) now also come from the file's own volume, not the
  directory's path text, which a junction could point elsewhere.

- Tests: **paced calls make progress with their I/O really in flight**
  (`tests/progress_uring.rs`, Linux, on a parallel io_uring queue:
  `conformance-linux` runs it on ext4 and XFS, where a missing io_uring
  fails). `copy_store` and a caller's scan, each paced (the call's one
  piece in flight), unpaced (several, at most `background_unpaced`) and switched from one to the other while it has
  pieces in flight, complete with their data intact (every word checked
  against its offset), under a watchdog that aborts a call waiting on
  itself in two minutes instead of hanging.
- Tests: **an idle store with v0.6's machinery is silent**
  (`tests/idle.rs`, every system): a second store, with the first in a
  `StoreSet` after a set barrier, a background `Submitter` that wrote and
  stays registered, and a `CommitHold` dropped halfway (commits going
  quiet inside the window), and still no thread wakes for the 60 s. G8b (`tests/hotpath.rs` under strace) measures two more
  windows, a background `Submitter` unpaced and paced (writes over the cap
  refused `Paced` and resubmitted): no futex call and no timed wait on its
  submit, reap or wait in either, nor in the commit-class window with an
  idle background `Submitter` registered.
- Format: **the export record** (`store_io_format::exportinfo`):
  the codec of `regions.info`, the record a file export (0.6) writes
  beside its data files: the source's block size, whether it was
  exported from a writable open, the most bytes a restore needs, the
  volume's facts (omitted entries, lost and stale table pages, regions
  copied in full and how far each was verified), and per region every
  attribute a restore recreates with one CRC-32C per 1 MiB of its data
  file. `decode` tells a foreign file or another version apart, checks
  the CRC-32C over the whole record before any other field, bounds every
  count by the bytes left, requires each list in ascending order and each
  region record's fields to agree with its kind, refuses a record over
  1 GiB, and allocates nothing (a view, its lists read in place); a
  record it accepts has one encoding, and `encode` writes only records
  `decode` accepts.
  `RegionName::as_padded` is new. Layout: FORMAT.md Part III; fuzz
  target `export_info`.

### Changed

- Harness: **G7 judges against fio's best read measured in each
  alternated round** (its QD8 and QD1 reads, the better of the two), as
  G20 does, not against a QD1 read measured once outside the rounds,
  which swung above the alternated baseline on two runs. The threshold is unchanged.
- Platform: **`Platform::free_space` and `Platform::dir_is_empty`**
  (required methods; a backend outside this repository must add them):
  the bytes this process may still write to a directory's file system
  (`fstatvfs` on Linux and macOS, `GetDiskFreeSpaceExW` on Windows, the
  simulator's capacity less what its files took), and whether a
  directory holds no entry, for an import's checks before it writes. A
  conformance scenario covers both on every backend.

### Fixed

- Engine: **a caller's scan on a store whose `background_io` is no power
  of two** (any multiple of 4 KiB up to 256 KiB is valid, 12 KiB say)
  failed at its start with `NotWritten(PoolExhausted)`, and so did a
  `copy_store` whose target asked for such a piece (its reader is paced at
  the target's piece on the source's device): the reads' buffers were
  asked for at exactly the piece's size, and the pool's classes are powers
  of two. They now come from the class that holds the piece.

- Engine: **a blocking write split into pieces, and a region's
  provisioning fill, stop at a poison** set by another operation
  (fail-stop, FAIL-01): each checks the store before every piece, submits
  none after the poison, waits for those in flight and returns `Poisoned`
  (an append's reserved range settled as a hole; a write so stopped may
  have some pieces on the media, none reported durable). Before, they
  submitted their remaining pieces.

## [0.5.1] - 2026-11-19

A safe pre-alpha: 0.5.0 with the fixes an independent review of it found (one medium, four low). No format change.

### Changed

- Engine and facade: **directory mode has a largest object**,
  `Directory::DEFAULT_MAX_OBJECT` (16 MiB), changed per handle with
  `Directory::with_max_object`: a `replace` larger than it is refused
  `NotWritten(TooLarge)` before anything is written, and `read` refuses a
  file longer than it before allocating anything (an independent review).
  **Compatibility:** an object over 16 MiB written by 0.5 is unreadable at
  the default; open the handle with a larger limit to read it.

### Fixed

- Engine: **a volume record's table page count is bounded** (an
  independent review): format 2 admits up to 2^30 pages, and the open
  read and kept one record per page, so a damaged or hostile container
  (a sparse file of any length costs nothing) drove an open's time and
  memory far past any store store-io creates, up to an allocation that
  aborts the process. A record claiming more pages than a create for the
  largest capacity makes at its table slot size is now refused with
  `Unsupported(FormatVersion)` before any page is read (a later version's
  larger table, or a hostile one: never a store to recreate).
- Engine: **damage to the newest copy of a header pair after a clean
  close is reported**: a slot whose newest commit's header copy was
  damaged served the previous value with nothing in the report. When the
  volume record says the last writer closed cleanly, a written copy that
  no longer verifies, and is not provably the served version's
  predecessor (its stored header CRC is not the one the served version
  records), is listed in `MetadataReport::lost_header_writes`: the served
  value may not be the newest written. It may also be a torn write an
  earlier crash left that no later write of the pair replaced, listed
  until the region's next header write. Right after a crash it may be a
  torn, never acknowledged commit, and is not reported (as before).
- Engine: **`Directory::read` no longer allocates a file's whole length
  unchecked**: a damaged, replaced or sparse object file could make it ask
  for any amount of memory. See the largest object size under Changed.
- Windows: **FAT and exFAT open past the attribute check**: their
  directory and file opens failed with `Io` (`ERROR_INVALID_PARAMETER`,
  87), since they do not answer `FileAttributeTagInfo`, so the probe
  never reached them to class them `Unsafe` as documented. Their
  attributes now come from the basic file information (they hold no
  reparse points; the reparse-point refusal still applies). Not yet run
  on a FAT or exFAT volume.
- README: a writable open does change the container (it writes the
  volume record and may heal one torn metadata write); only a read-only
  open, a scan and a lock acquisition change nothing.

## [0.5.0] - 2026-11-09

### Added

- Tests: **fencing after a killed owner on Windows** (`store-io-win`'s
  `tests/kill.rs`, run once in CI). A child process holds the ownership
  lock with 512 MiB of unbuffered writes in flight (odd rounds issue them
  from threads that have exited) and is killed; the new owner's writes,
  made the moment it holds the lock, are never overwritten by the dead
  owner's. The lock is on the store's own handle and the writes go
  through the queue's own handles, so this rests on behaviour Microsoft
  does not document: a killed process's lock is not free until its
  in-flight writes have completed or been cancelled. On the dev box it
  held in 250 rounds at 512 MiB in flight (1,250 in all); the same
  writes made at the kill without waiting for the lock were overwritten
  in 7 of 10 rounds, and the test without that wait failed 5 runs of 5.
  PLATFORMS.md drops "fencing after a killed process is unverified" from
  Windows' known limitations, and DURABILITY.md the kill test from its
  planned work.

- Harness: **`--settle <S>`**, seconds idle before each workload, each
  of `gates`' inner workloads and each of G13's reruns (10 by default, 0
  to skip; recorded in the report; CI's gates on a memory-backed device
  run with 0), so that a workload's first system does not pay for a
  consumer drive's recovery from the previous workload's writes (v0.5).
  One earlier run measured store-io's durable appends at 0.12x raw right
  after another workload, and the same calls, run again moments later,
  at 0.8x.

- Tests: **the open TODO test gaps closed** (v0.5). A region header pair
  whose winner has an unknown read-only-compatible feature keeps its
  bytes through every call that could touch it (its release is refused);
  such a feature in a table page or the volume record opens the store
  read-only, writing nothing. A lock failure other than a holder is `Io`
  at create, open, read-only open, copy and directory changes. Format 1's
  `HeaderInvalid`, `HeaderMismatch` and `HeaderReleased` on a damaged
  store. The simulator gained `FaultPlan::fail_lock` (the n-th lock).

- Tests: **every format-2 integrity guard has a mutation entry** (v0.5).
  An audit of every guard and every change format 2 makes found 58
  guards without one: 50 now have an entry its tests kill, and 8 are
  listed with why they have none (backstops no outside path reaches,
  behind the store-wide frozen refusal; an invariant; an exactness rule;
  an equivalent check). `dev/tools/mutate.py` gained joint entries for
  guards held in layers. New tests: a poisoned store's close, a failed
  release's region, a panic inside a provisioning, the 2^32-block
  growth bound, a torn copy's `meta_seq` never reused, a reread volume
  record naming another table. Ten more crash enumerations: a
  takeover, a keyed provisioning into freed space, two commits to one
  page, growth from a header one extent ahead, a release of two
  extents, a repair of a region cut short, an accept of two pages and
  one of a page whose region lists an extra extent, `copy_store` from
  format 1 and with `accept_stale_pages`.
- Tests: **the idle check on every system** (v0.5). `tests/idle.rs`
  ran on Linux only; it now also runs on macOS (per-thread CPU time
  from `proc_pidinfo`, storage bytes from `proc_pid_rusage`) and on
  Windows (per-thread context switches and CPU cycles, from
  `NtQuerySystemInformation` and `QueryThreadCycleTime`), in CI. An
  exercised store left idle for 60 s: no thread it started wakes,
  runs, starts or exits. A control thread woken once mid-window must
  be seen, so the counters cannot be blind. On Windows the system's
  own thread-pool workers (unnamed, started in `ntdll.dll`; CI runners
  start them now and then in a process with no store at all) are not
  watched, and a test holds store-io to never using that pool.
- Platforms: **the macOS backend** (v0.5 macOS M1-M4, D-133, D-134):
  `store-io-posix` builds on macOS, and `NativePlatform` is its
  `PosixPlatform` there.
  - **I/O and flushes.** `pwrite` and `pread`, one system call per
    operation, inline or on the submit pool. Every flush is
    `F_FULLFSYNC`.
  - **The flush check.** At every writable create or open, unless the
    volume has refused, one `F_FULLFSYNC` of the container and one of its
    directory. A platform keeps each volume's answer, shared by every
    handle opened through it: not asked, accepted (never weakened
    afterwards), or refused (the store is Unsafe, and an overridden store
    runs on `fsync`).
  - **Locks.** Open-file-description locks on macOS 14 and later,
    `flock` before.
  - **Space.** `F_PREALLOCATE` growth and `F_PUNCHHOLE` release. No
    allocation inside a file (the engine writes a capped region's slack).
  - **The probe.** `fstatfs`, DiskArbitration and IOKit. A store on APFS
    on the Mac's own drive is meant to be flush-required (not yet
    confirmed on real hardware). External, USB and Thunderbolt
    devices, disk images, removable media, SD cards, RAID sets and
    anything not identified are Unverified (`Reason::DeviceNotInternal`,
    `DeviceFacts::internal`). FAT, exFAT, FUSE and network volumes are
    Unsafe. Nothing is power-safe.
  - See PLATFORMS.md section 5.
- Tests: **one portable format, checked** (`tests/portable.rs`): a fixed
  scenario makes the same container on Linux, Windows and macOS, byte for
  byte except what any two creates differ in (the volume id, the creation
  time, a keyed region's fill key and fill, the CRCs over them) and the
  bytes the format leaves undefined (free space, a released region's
  included), with zero fill and with keyed fill. What the mask hides is
  checked consistent first (one volume id, every payload CRC, one creation
  time, every pair's chain). A container made on Linux
  (`tests/data/portable/`) opens, reads back and takes writes on every
  system.
- Tests: the macOS backend's own tests on CI's macOS runners:
  - the flush state;
  - the lock across descriptions, and a killed owner's lock released;
  - allocation and release by block counts;
  - a RAM disk image;
  - the runner's own device.

  Mutation entries for the macOS and Windows backends are run by a
  Mutation job on each system (`dev/tools/mutate.py --only-platform`;
  entries are tagged by file).
- Engine: **`MetadataReport::damaged_slots`** (v0.5 E7 C4, spec §9: the
  report lists every candidate and damage): each damaged slot of the
  volume record and the table pages, slot A or B, as `SlotDamage::Older`
  (the winner's predecessor, reported only), `InFlight` (the torn write a
  writable open heals) or `Damage` (its pair stale or lost); `Display`
  prints them.
- Tests: crash enumeration over every format-2 change and inside the
  open (v0.5 E7 C1-C3; the simulator's `CrashMode::Exact`, step probe,
  power cut, settled metadata, `kill`), and the damage matrix
  (`format2_damage.rs`: 52 cases, each kind of damage the judgement
  tells apart, eight pairs, three histories; the spec's verdict and
  every way out). The audit (E7 C5) judges the
  media itself with the format crate's judgement and holds every open to
  it, checks free space as the complement of what is allocated and the
  tags' charges against the regions, and checks the clean close. The
  real-kernel crash replay (`tests/crash.rs`, ext4 and XFS, E7 C6) now
  covers provisioning, growth within and beyond capacity, recycle,
  release, and a repair after the container is cut short.
- Docs: DURABILITY.md section 13 describes the crash enumeration and the
  replay; PLATFORMS.md states that NTFS has no crash replay (no write log
  on Windows) and what stands for it.
- Harness: `examples/g1probe.rs` (Linux), the probe that found where a QD1
  durable write's time over the raw primitive went (G1): each side's
  write and flush halves, their thread CPU, and buffer variants of the raw
  side; its doc says how it was run (alternated on CI runners, and under
  callgrind at two write counts).
- Docs: GUIDE section 15, a damaged region table and its three ways out
  (`repair_unavailable`, `accept_page_rollback`, `copy_store` with
  `accept_stale_pages`); API.md rows for `frozen`, `repair_unavailable`,
  `accept_page_rollback`, `repairs` and the copy's new report.
- Engine: **`CopyOptions::accept_stale_pages`** (v0.5 E6 C4, spec §12
  "What `copy_store` copies"; CLI `store-io copy --accept-stale-pages`):
  `copy_store` copies a source its open left frozen (a stale or lost
  table page) or with entries it cannot serve, instead of refusing it,
  the way out of a store no repair can mend in place. Every usable
  region by its recorded data size; a region of a stale page **in
  full**, its whole capacity plus the extra extent its header lists when
  that overlaps no other region's footprint, no reserved span and no
  other extra extent, its recorded data size reported
  (`CopyReport::verified_up_to`); unavailable regions and entries of an
  unknown kind left out (`CopyReport::omitted`); a lost page's regions
  unknown (`CopyReport::lost_pages`); every stale page reported
  (`CopyReport::stale_pages`: its newest commit is given up, so a region
  it created is missing and one it released is back); a region that may
  hold another region's bytes copied and reported
  (`CopyReport::superseded`: possibly superseded, or, D-130, of a stale or
  possibly accepted page while another page is too or lost). A
  slot's object is copied as committed. The CLI lists all of it and exits
  with status 3 when it lists anything. **Breaking:** `CopyReport` gains those fields and is no
  longer `Copy`; `CopyOptions` gains the field (construct it with
  `..CopyOptions::default()`).
- Engine: **`Store::repair_unavailable(id)`** (v0.5 E6 C2, Q6, D-112):
  releases an unavailable region's table entry (one
  `unavailable_regions()` lists, or, named by its id, an entry of a kind
  this version does not know): its page is written without the entry,
  durably; the bytes are not touched; its space becomes free where no
  other region's footprint lies (exactly what the open reserved for it is
  taken away, never more: a span covering another region's bytes keeps
  them allocated); its usage leaves its tag; its name is free; growth is
  allowed again once no entry names space past the container's end.
  Refused while allocation is frozen (`NotWritten(Frozen)`), on a
  read-only store, for a usable region or an unknown id (`NotFound`), on
  format 1, and for an entry another verdict of the open rests on
  (`NotWritten(Overlap)`, naming the region: one it supersedes, which is
  read-only and may read another's bytes, so the entry stays until the
  store is copied; or one it demoted by an overlap or a name, repaired
  first). **`Store::repairs()`** returns what this handle's
  repairs did (`Repair`: `EntryReleased`, `InvalidEntryReleased`), for
  the caller's own log; **`Store::frozen()`** says whether allocation is
  frozen now. `Store::report()` stays what the open found;
  `unavailable_regions()` and every check use the live state (v0.5 E6
  C1).
- Engine: **`Store::accept_page_rollback(pages)`** (v0.5 E6 C3, spec
  §12): each named stale page (`metadata.stale_pages`) has its winner
  rewritten byte for byte into its failed slot at the next `meta_seq`,
  durably, and read back (retried once); once the new copy reads back as
  the winner the page is Confirmed: whatever its lost commits held is
  given up and the extra extents counted allocated for it are free.
  Once no page is stale or lost, allocation is no longer frozen and the
  regions are writable (never one possibly superseded, or one whose
  header carries a read-only-compatible feature this version does not
  know); not before, since a region of an accepted page may be one a
  lost commit released whose space another stale page's lost commit
  handed out (D-130); across a reopen too, by the trace the accept
  leaves (its page's two slots hold the same payload, as after a heal:
  while any page is stale or lost, the open keeps such a page's regions
  read-only). An accepted page's `next_seq` is raised (by 4,096, written
  by its next commit), so the region ids its lost commit gave out are not
  given out again (unless more than 4,096 provisionings failed on that
  page between its last two commits). A Confirmed page whose older copy is
  damaged counts as possibly accepted too (the twin may have decayed).
  Every named page is checked before any is written.
  Recorded as `Repair::PageAccepted`; a Confirmed page is left as it is.
  Refused for a Lost page (`NotWritten(NotReady)`, its slots named: such
  a store is copied), a page the table does not have
  (`NotWritten(OutOfBounds)`), a page holding an entry past its own write
  (`NotWritten(Frozen)`, the entry named: copied too), on a read-only
  store and on format 1. A rewrite that does not read back with both
  slots Valid and the same (`Corruption(MediaError)`, or `Io`) poisons
  the store: the copy is
  durable at a `meta_seq` memory cannot count, so the next open decides
  the page.
- Engine, format 2: **the open's step 4 is stable** (v0.5 E6 C2, D-129).
  Before a release or a repair removes an entry, step 4 (overlaps,
  names, possibly superseded) is judged again over what would remain,
  and the removal is refused (`NotWritten(Overlap)`, naming the region)
  if a region it demoted would be served at the next open, or one
  possibly superseded would be writable again (judged only when some
  region is demoted or superseded: a healthy store pays a scan of the
  unavailable entries and the live regions). What a
  failed region header may have written is judged by the header alone,
  never by the file's length (a later growth changed it), and by its
  whole span when it lists fewer extents than its entry (a header rolled
  back); step 3 decodes headers without the file's length too (each
  committed extent is checked against the span). An unavailable entry
  whose name decodes counts for names: a usable region of its name with
  a lower or equal `footprint_seq` loses it (spec §9 step 4 amended:
  before, an entry failing step 3 let an older one of its name be served,
  an acknowledged write possibly hidden by a region that came back after
  growth). A table page holding an entry whose `footprint_seq` is past
  the page's own write (only damage writes one; the open counts it newest
  of all) is never rewritten with it: writes that keep it are
  `NotWritten(Frozen)` naming it, provisioning places nothing on that
  page, growth and release refuse before any I/O, and a torn write of it
  is not healed (the page is left stale).
- Engine: **`copy_store(platform, from, to, CopyOptions)`** (v0.5 E5
  C1): copies a store (format 1 or 2) into a new format-2 store in
  another directory, returning a `CopyReport` (regions, bytes, the
  source's format). The source is opened read-only and never written.
  A source with unavailable regions or table entries that do not decode
  (`NotWritten(NotReady)`, the first in the error's context), a stale
  or lost table page (`NotWritten(Frozen)`) or a slot object larger
  than a format-2 slot holds (`NotWritten(TooLarge)`), or a target
  directory already holding a store (`AlreadyExists`), or one whose
  contents cannot be looked at (`Io`), is refused before anything but
  the target directory is created. A copy holds the lock on
  `store.sio.copy-lock`
  (`COPY_LOCK`, created in the target directory and kept) throughout:
  a second copy into the same directory is `Locked`. Every region is
  recreated with its name, kind, data size (zero too), cap, tag, region
  generation (a format-1 slot's is 1), fill pattern and fill key, laid
  out anew in one extent (an uncapped region's capacity past its data
  size is not kept), and its whole data area copied (append regions
  too: as after any reopen, the caller's `resume_at` from its own
  records sets the append position); a target device that needs larger
  blocks than the source's, or a region whose data size is not whole
  target blocks, is refused (`NotWritten(Misaligned)`). The
  target is built under `store.sio.copying` (`COPYING`; one left by a
  crashed copy is removed by the next), made durable by one barrier,
  closed, then renamed into place by a rename that never replaces (a
  store created there meanwhile is kept and the copy is
  `AlreadyExists`) and the directory flushed: after a crash the target
  name holds nothing or the whole copy (`DurabilityUnknown` if the rename
  or that flush failed: the copy may or may not be in place).
- Facade: **`store_io::copy_store(from, to, CopyOptions)`** on the native
  backend (its Linux tier from `opts.store.linux_tier`), and
  `CopyOptions`, `CopyReport`, `COPYING`, `COPY_LOCK` re-exported (v0.5
  E5 C2). CLI: **`store-io copy [--override-refusal] <old> <new>`**
  copies a store and prints what it copied (`--override-refusal`
  creates the copy even on a device store-io refuses; a refusal without
  it names the flag); a test runs the binary on the real file system.
  README, `docs/API.md` and `docs/GUIDE.md` list them.
- CLI: output piped into a command that stops reading (`| head`) ends
  the tool quietly instead of a "Broken pipe" panic.
- Platform (**breaking** for outside implementers of `Platform`, who must
  add it): **`Platform::rename_noreplace`**, a rename that fails with the
  platform's "already exists" error rather than replace. Linux:
  `renameat2(RENAME_NOREPLACE)`, falling back where the kernel or file
  system lacks the flag to `linkat`, a directory flush, then `unlinkat`
  (a crash may leave both names, never neither). Windows:
  `FileRenameInfoEx` without replace. A conformance check covers it on
  every backend.
- Simulator: `FaultPlan::fail_open` (every open of one named file in one
  directory fails with a given code) and `World::set_evidence` (the
  evidence `probe` returns from then on).
- Engine: **`RegionOptions`** (`size`, `max_size`, `validate`) and
  `Store::provision_{append,page}_region_with`,
  `Reservation::provision_{append,page}_region_with` (v0.5 E4 C10; the
  existing calls are `RegionOptions::default().size(bytes)`); re-exported
  as `store_io::RegionOptions`. A region with `max_size` (container format
  2, still behind the hidden `StoreOptions::container_format`; format 1
  returns `Unsupported(FormatVersion)`) is one extent of its cap (at least
  its size), flagged capped in its entry and header and charged whole to
  its tag (and a reservation): it grows to the cap in one run with no new
  space, and past it is `NoSpace(RegionLimit)`. Only the header blocks and
  the data are filled and verified; the rest of the cap is allocated
  without being written where the system can (Linux), and written with
  the region's pattern on Windows (NTFS zeroes everything below a write
  past a file's valid data, so unwritten slack would cost the next write
  after it) and macOS (which cannot allocate inside a file), there at the
  cost of writing the whole cap at provisioning (each growth within it
  writes its range again, as everywhere). The same rule now covers
  the rest of the extent a growth beyond capacity adds. A cap below the
  size is `NotWritten(InvalidOptions)` before any I/O.
- Engine: **store-wide region defaults** (v0.5 E4 C11):
  `StoreOptions::region_defaults` (an open-time choice, never stored;
  each open may give others, applying to regions provisioned from then
  on) and `Store::provision_{append,page}_region_default(name)` (and the
  same on `Reservation`), refused with `NotWritten(InvalidOptions)` when
  the store has none; checked when used, so defaults a call would refuse
  never fail an open.
- `store-io-core`: `NotWrittenCause::InvalidOptions`.
- Simulator: `SimConfig::valid_data_model` (NTFS's valid data length: the
  bytes a write starting past a file's valid data would have zeroed first
  are counted in `World::gap_fill_bytes`; `range_state` reports a range
  past it not valid; a crash or a shrink cuts it back);
  `World::is_unwritten`; a world that completes more than
  `SimConfig::runaway_writes` writes (default 500,000), or holds more than
  1 GiB of unflushed writes in a volatile cache, panics (a write that
  never stops fails its test instead of exhausting memory).
- Engine: **growth beyond capacity** in format 2 (v0.5 E4 C9, still
  behind the hidden `StoreOptions::container_format`): `grow` past the
  capacity adds one extent of at least 1 MiB and an eighth of the
  capacity, placed after the region's last extent when that space is free
  (one run: I/O there is never split), else by first fit, else past
  everything allocated. Under the region lock and the metadata lock the
  new range is filled with the region's pattern, flushed and verified (the
  rest of the extent allocated, unwritten; on Windows the whole extent is
  written); the region header is written listing the extent, then one
  table page write commits the new `data_size`, `capacity`,
  `extent_count`, span and `footprint_seq`. A crash before the commit
  leaves the old size, the header possibly one extent ahead (that extent
  reported in `extra_extents`; free, unless the region's page is stale);
  the next growth first rewrites such a header with the committed extents
  only, so a copy listing an extent the region does not have is only ever
  one extent ahead of the entry, which the open ignores. Refused before
  any write: a
  capped region `NoSpace(RegionLimit)`, a header listing as many extents
  as it can hold `NoSpace(Extents)`, the tag's cap `NoSpace(Caller)`;
  running out of space during the growth is `NoSpace(Growth)`; after any
  refusal the space accounting is as it was (the container may have
  grown). The region map gains runs while I/O runs on it (append-only
  atomics in chunks that double, so its memory follows its runs; loom
  models of readers racing growths). An append region keeps the completion
  ring sized when it was opened, provisioned or recycled: grown past that
  size, it allows at most the old ring's blocks in flight until it is
  reopened or recycled.
- Engine: **growth within capacity** in format 2 (v0.5 E4 C8, still
  behind the hidden `StoreOptions::container_format`):
  `AppendRegion::grow`, `PageRegion::grow` (to at least `new_size`,
  rounded up to the block; returns the new size; at most the current one
  writes nothing) and `capacity()`. Under the region lock the new range is
  filled with the region's pattern (keyed by region offset, across runs),
  flushed and verified; one table page write commits the new `data_size`
  (`footprint_seq` unchanged); then the region map's length and the
  append frontier's limit are raised. A crash before the commit leaves the
  old size. While a table page is stale or lost it is `NotWritten(Frozen)`
  (stricter than the spec, which freezes only growth beyond the
  capacity); format 1 returns `Unsupported`. Space accounting follows
  (logical bytes; the capacity was already counted).
- `store-io-platform`: `Platform::allocate_range(file, offset, len)`:
  allocates real blocks inside the file, never changing its size or a
  written byte (blocks it allocates read as zeros until written); a
  range past the end, or a read-only handle, is refused. Linux:
  `fallocate` with `KEEP_SIZE` (`EOPNOTSUPP` where the file system cannot
  allocate inside a file); Windows: nothing to do in a plain NTFS file,
  a sparse, compressed or integrity-stream one refused as unsupported (a
  write there may still need space). A copy-on-write file system may
  still allocate when the range is written. For format 2's capped regions
  (v0.5 E4 C6). A conformance scenario runs on every backend.
- Simulator: `range_state` now reports unwritten what no write has
  covered: a hole a `Deallocate` release punched (a trim in place
  punches none), a file's growth, and anything past its end (it used to
  report everything written); `FaultPlan::fail_allocate_range`,
  `World::range_allocations`.
- `store-io-format`: `footprint::{Run, runs}`, a region's extents in data
  order coalesced into runs, extents adjacent in the file (spec §11). The
  engine's region map is built from them (v0.5 E4 C2): a region in several
  runs maps each range to its run, refuses one that crosses a run in every
  build, and its reads and scans stop each device read at a run's end; a
  region in one run (every region until format 2's growth) pays one
  comparison more. The `meta2_decode` fuzz target checks the runs of every
  header it accepts.
- Simulator: `FaultPlan::fail_release` (the n-th `release_range` fails)
  and `World::releases`.
- Engine: **regions in container format 2** (v0.5 E2b/E3, still behind
  the hidden `StoreOptions::container_format`):
  - The open checks every region of every page that is not Lost (spec §9
    steps 3-6): its entry, its header pair, and its footprint
    (`store_io_format::footprint::check_region`: the header agrees with
    the entry; the committed extents sum to the capacity, lie inside the
    span and past the table area, overlap neither each other nor the
    header blocks). Usable regions are then settled: of two that overlap
    or share a name the one with the lower `footprint_seq` becomes
    unavailable (both on a tie); an unavailable region never demotes, but
    a usable one its own extents overlap with a newer sequence is
    possibly superseded (read-only). All of this happens before the open
    writes anything. Regions on a stale page, possibly superseded, or with
    an unknown read-only-compatible header feature open read-only; a
    region of several extents opens mapped by its runs (extents adjacent
    in the file coalesced, spec §11): reads, scans and writes cross runs
    in data order, each device operation inside one run. A blocking
    write's buffer across a run's end is written in place, a piece at a
    time, no buffer taken for a piece; a `Submitter`'s operation across
    runs keeps its row, one piece in flight at a time, the caller's
    buffer rotated between pieces and handed back with its bytes in
    order. One ticket and one completion either way, never `untorn`; a
    piece that fails, comes back short or is refused ends the operation:
    a write is `DurabilityUnknown` (poisoned), a read comes back with its
    error, or short (trimmed to the bytes read, in order). A 512 B
    append region opens the store read-only until §13.
  - Free space is the complement of every footprint, unavailable span and
    (on a stale page) extra extent; `SpaceReport::released` in format 2
    is that free space less what reservations hold.
  - Provisioning: first fit over the free space, else the tail (large
    data aligned as in format 1); fill, flush, verify; the header; then
    one page write carrying the entry, whose `footprint_seq` is that
    write's own `meta_seq`. Reservations work in format 2.
  - Release: the region drained, its lock (the header mutex) before the
    metadata lock; the page written without the entry (the commit;
    `next_seq` never reused), then the header Released, the data
    deallocated, free space recomputed.
  - Recycle: one header write under the region lock, the region
    generation one more, exactly the entry's extents (an extra one
    dropped), fill, key and flags kept. Slot commit: the object after the
    header's 64-byte fixed part (`object_len` bytes, capacity B - 192),
    the fixed part kept; a slot reads its object back from it.
  - The open reads the region header pairs many at a time (up to the
    queue depth in flight, as buffers allow), a pair whose slot B follows
    its slot A (every region provisioning makes) in one read of both, and
    from 16 regions (entries that passed the entry checks) on a queue of
    its own that keeps several reads in flight (a blocking
    call's lane runs one at a time on Linux, D-104). A failed read of both
    slots is read again slot by slot. An open of 65,536 regions
    (`harness/examples/open_scale.rs`): Windows 9 s to 1.0 s, near the
    disk's 4 KiB random-read rate (fio, 64 in flight); Linux (WSL,
    io_uring) 2.5-3.3 s, the virtual disk's rate (fio, 8 KiB, 64 in
    flight, NOWAIT: 24k a second), and 4.4-5.2 s on the synchronous tier
    (whose submit pool such an open now starts, as the first parallel read
    would). New: `store_io_buf::BufPool::class_len`;
    `store_io_sim::World::queues`.
  - New: `NotWrittenCause::Frozen` (allocation refused while a page is
    stale or lost); `Unavailable::{EntryInvalid, ExtentsInvalid,
    Overlaps, NameTaken}`; `MetadataReport::{invalid_entries,
    extra_extents, superseded, shares_reserved, stale_page_agreement,
    lost_header_writes, truncated}` (`lost_header_writes`: a region header
    slot that verifies with a newer generation than the version served, a
    recycle or slot commit possibly lost, spec §8); `store_io_format::meta2::RawEntry::{name,
    name_and_kind}`; `RawEntry::check` bounds the capacity by the span.
  - Tests against media from an independent writer
    (`tests/format2_util/craft.rs`) and judged by an independent audit of
    the raw media (`tests/format2_util/audit.rs`): power failing at every
    write of a provisioning and of a release, every write and flush
    failing in turn, a torn page write healing.
- `store-io-core`: `errno::is_lock_held` tells a lock another holder has
  from a file system that cannot lock.
- `store-io-format`: **container format 2, first step: the slot header.**
  `SlotFields` and `Expect` name the format (`FORMAT_1` or `FORMAT_2`); a
  format-2 slot carries `meta_seq`, the store-wide metadata sequence number,
  at byte 96 (at least 1 for the volume record and table pages, 0 for
  region headers), and its header is exactly 128 bytes. A reader refuses a
  slot of any format but the container's. `header_facts` reports what a
  failed slot's header still shows (its stored header CRC, and for a slot
  whose header passes every check but the payload CRC, its generation and
  `meta_seq`): what the format-2 open uses to tell a torn write from
  damage. The engine still writes format 1; format 2 is specified ahead of
  the code. Tests, a fuzz target extended to both formats, and five
  mutation entries.
- `store-io-format`: **format-2 payload codecs** (`meta2`): the 64-byte
  volume record (`VolumeMeta2`: the table's page count and entries per
  page, `clean_close`, must-understand `flags`); table pages
  (`encode_page`, `decode_page`) with 96-byte entries (`RawEntry`, checked
  into `Entry2` against `EntryLimits`, so a bad entry makes only its region
  unavailable and its clamped span stays reserved); region headers
  (`encode_region_header`, `decode_region_header`) with an extent list or a
  slot object. Payload lengths are exact. Tests for every rule and every
  truncation, a fuzz target (`meta2_decode`, canonical round trips), and 21
  mutation entries.
- `store-io-format`: **the format-2 tear judgement** (`judge`): given both
  slots of the volume record and every table page (status and header
  facts), it decides each pair's standing (Confirmed, Unconfirmed, Lost,
  Refused for a newer format, which fails the open),
  which failed copy is the one metadata write a crash can leave torn (to be
  healed), and whether the open may write. A failed copy is that write only
  if it is the next generation chained to the winner, its `meta_seq` is one
  above every other numbered slot (or its header is unreadable), it is the
  only such copy, and the store was not closed cleanly; a page's torn
  write is healed only when nothing else is damaged, the volume record's
  whenever it is the one candidate; an unreadable copy is always damage; a
  damaged or lost volume record disables page healing (and, with a page
  candidate, writing). Pure and allocation-free. 29 tests on slots written
  by a small store model, a fuzz target (`judge`) that checks heal,
  refusal, writability and every pair's standing against a brute-force
  reference written from the specification, and 25 mutation entries.
- Engine: **format-2 stores can be created and opened**, behind hidden
  options until format 2 is complete (not yet the default, and holding no
  regions yet: provisioning and reserving in one fail
  `Unsupported(FormatVersion)` until the regions arrive). Create makes
  every table page durable before it writes the volume record. An open
  reads every page (a slot whose read failed is read once more; a slot
  that read is never read again), applies the tear judgement, rewrites the
  one torn metadata write a crash can leave (at that write's own
  `meta_seq`, or the next one when its header is torn too), and reports
  what it found in `StoreReport::metadata` (`MetadataReport`: whether the
  last writer closed cleanly, stale and lost pages, a damaged volume
  record, what was healed (`Healed`), whether allocation is frozen, why a
  writable open was made read-only, and how many reads were retried). The
  format is read only from a header whose CRC verifies. A page or volume
  record of a newer format (a longer volume record included) fails the
  open; one carrying a read-only-compatible feature this version does not
  know opens read-only; a page that fails the page checks is lost, and
  then no page's torn write is healed. A writable store records a clean
  close when its last handle drops (not during a panic, and not when
  poisoned). Create takes over the remains of a crashed format-2 create
  (generation-1 table pages, empty or torn, and generation-1 volume
  records only when their payload is torn; past format 1's size bound, at
  least one of these) and nothing else: the file grows past format 1's
  bound only once page 0 is durable, so a crash that leaves a larger file
  always leaves one. `StoreReport::format` names the container format
  (also in its `Display`). 39 simulator tests, among them a power failure
  inside a create at each of its writes, and 41 mutation entries.
- Engine: **flushes in flight** (`StoreOptions::flushes_in_flight`, 1 to
  4, default 1). A store can run several flushes at once, for drives that
  execute flushes in parallel (NVMe). Each runs on a handle and queue of
  its own: the container reopened from the store's own handle
  (`Platform::reopen`, new; never by name, so a rename cannot put another
  file under it), without the ownership lock, so each reports its own
  failures. A receipt still needs every flush up to its own to have
  succeeded: a flush finishing before an earlier one satisfies nothing
  until the earlier one has succeeded, and any failure poisons the store.
  Metadata writes lead their flush only on the main handle's slot, and a
  full flush of the main handle holds that slot. Platforms run one unless
  a flush through any handle persists the whole file and failures are
  reported per handle (`Platform::flush_errors_per_handle`, new: Linux
  4.16 and later, and the simulator); the number run is in
  `StoreReport::flushes_in_flight`: 1 also for a read-only store (a
  format-2 store found read-only at open included: its extra flush queues
  are closed and it opens no flush handles) and for a device that needs no
  flush, and fewer than asked when a handle cannot be made (its queue is
  closed too). `DomainStats` counts the most that overlapped
  (`peak_in_flight`) and those that finished early (`out_of_order`). The
  stuck-operation report treats every flush lane as a flush. The harness's
  G15 measures eight writers at 1, 2 and 4 (and the number each run
  actually used). The default stays 1: 2 and 4 gained nothing on CI's
  memory-backed device (43,329, 42,816 and 42,959 durable writes a second)
  and lost on a WSL virtual disk (1,314, 974 and 595); there the
  eight-writer runs at 1 (median 1,374) made 3.3 times the durable writes
  of fio's eight writers flushing after every write (421), and on CI 0.68
  times (43,329 against 63,899), where a flush is cheap (fio flushing
  after every write kept 46% of its writes, against 1% on WSL). Tests:
  domain tests for out-of-order completion, a failure behind a success,
  poison during a flush, the issue window and slot 0 for the main handle;
  three new loom models; simulator tests (the wiring and end to end: every
  acknowledged append survives a power failure, with and without a failed
  flush, at 1 and 4 in flight, with flushes shown to overlap and reorder);
  two tests that metadata and full flushes of the main handle wait for its
  slot; tests that a queue left without a handle is closed and that a
  format-2 store found read-only opens no flush handle and closes its
  extra queues; a test on the real file system. Data leaders take the main
  handle's slot last, so metadata operations are not starved. At the
  default of one flush, provisioning's full flush now holds the slot, so a
  data barrier that needs a new flush waits for it instead of running
  beside it (two flushes on one handle could split one failure report). 14
  new mutation entries; 6 repointed.
- `store-io-sim`: `FaultPlan::fail_reopen` (the n-th reopen of a
  writable file makes no handle) and `World::reopens()`.

### Changed

- Engine: **durable writes 1.4-1.8x faster with four or more writers
  where a flush is cheap** (D-139). A barrier that must wait now gives
  its processor up, up to 32 times, before it sleeps. Over null_blk on
  CI's virtual machines, against the previous build on the same runner:
  eight writers 1.56-1.71x, level with or above eight writers each
  flushing their own write; four writers 1.62-1.76x; sixty-four
  1.41-1.50x; 0.36 sleeps a write against 1.3. One writer is unchanged.
  Two writers now each flush (1.00 flushes a write, was 0.69) and go
  1.08-1.22x faster. A device whose flushes outlast the yields gains
  nothing and pays nothing measurable: waits that keep running out stop
  yielding and try again once every few hundred (a local NVMe drive, and
  CI's Windows and macOS runners: unchanged within noise). The yield
  changes how a barrier waits, never when it is satisfied: a barrier
  still returns only on `done >= need`, and `done` still advances, under
  the lock, over an unbroken run of successes. Found chasing a G15 that
  passed or failed with the runner's CPU. The harness's concurrent and
  lone regions are larger: at the new speed a point filled its region at
  or just after the opening of its window.
  `harness/examples/g15probe.rs` is the probe.

- Engine: **`copy_store` about 2-3x faster** (D-137). A copied append or
  page region's data is now its provisioning's fill: the source's bytes
  are written once, into the data area, instead of the fill pattern
  first and the data over it, and the source is read by its scan
  pipeline on a second thread while the fill writes. The same flush,
  verification, header and table commit follow, so a crash still leaves
  no store under the target name, or the whole copy. Measured on the dev
  box's NVMe drive (NTFS), a 4 GiB region: 0.83-1.31 GB/s before,
  2.51-3.01 GB/s after, about 60% of the slower of the drive's read and
  write (the streaming copy of v0.6 is to reach 80%). Slot regions, and
  the full copies of a stale page's regions (`accept_stale_pages`), are
  copied as before. A
  data size the target's blocks cannot hold is refused before that
  region is provisioned, naming the source's region; a reader thread
  that cannot be started is `Io { op: Queue }`; a source read cut short
  in such a region is `Corruption(MediaError)` at the missing bytes (was
  `Corruption(Metadata)`). The reader holds at most 10 MiB of the
  source's bytes (outside the buffer pool), whatever `max_io` is.

- Engine: **a page write of one chunk within one run is one direct write**
  on an idle inline queue (`PageRegion::write`, so `write_durable`): no
  stream, mapping or pump between the copy and the system call, settled
  exactly as the pump settles a performed write; any other lane gets the
  same staged buffer through the pump (G1 P4b). Per durable write: about
  29 cold instruction lines, 16 cold data lines and 260 instructions
  fewer.
- Harness: **G6 measures store-io's zero-copy sequential writer both 8
  deep and 1 deep** and gates the better against fio's better (its QD8
  asynchronous run or its synchronous one), each side's best
  configuration; and the 8-deep run must still reach 90% of fio's QD8
  (a broken pipeline must not pass on the 1-deep run). On a runner where
  fio's synchronous loop beat its QD8
  run (10,277 against 8,784 MB/s) G6 failed although store-io's QD8 run
  matched fio's (97%): it had no 1-deep run to compare. fio's synchronous
  run now alternates with store-io's in three rounds, as its QD8 run
  already did (D-140); it ran twice, a minute or more before them. The
  gate has not moved. One Xeon 6975P-C runner failed the old way, 1-deep
  8,289 MB/s against 9,315 (89%); seven gate runs on Xeon 6 runners since
  pass, 0.93-1.02x of fio's synchronous write. That does not say the 89%
  was noise: on the 6975P-C that write stays ahead (0.93x and 0.99x).
  The range of three runs tends to be wider than that of two, so a
  result just under the gate is likelier to read NOT RESOLVABLE than it
  was.
- Harness: **G3 compares alternated runs** (D-141). Against raw it is
  judged on G1's 20 alternated rounds, as the ratio of the two sides'
  mean latencies (W1's rate is the same statistic, so nothing store-io's
  caller pays left the measurement), with G1's rule: PASS when the worse
  of the median and the pooled ratio reaches 90%, NOT RESOLVABLE when
  the median's interval does. Against fio, three runs of W1's page write
  now alternate with fio's three. Both used to compare windows minutes
  apart, and a noisy Xeon 6973P-C runner failed at 0.878x of raw while
  G1, alternated on it, measured 93%. W1 runs once in a gates run (its
  second run fed only that comparison). On ten runners since: against
  raw EPYC 0.94-0.96x, Xeon 8370C 0.92x, and Xeon 6975P-C 0.902x and
  0.904x (intervals 0.901-0.906): there the margin is real and thin,
  0.39 µs over a 3.5 µs raw write; against fio 0.94-1.01x.
- Engine: **the flush domain's statistics `led`, `peak_in_flight` and
  `out_of_order` are counted under the slot lock** a leader holds anyway,
  not as atomics on a cache line of their own: per durable write, two
  locked read-modify-writes and about 13 cold cache lines fewer (G1 P4a).
  `domain_stats()` reads them under that lock: a consistent snapshot.
- Format 2: **a slot's `compat_flags` are kept on every rewrite** (they
  were written as 0). A pair's first write records 0; each later write
  carries its winner's bits, known or not, so the may-ignore bits a
  later release sets survive an earlier release's rewrite. No bit is
  defined yet, so no container changes. Decided before the format
  freeze (the format-2 draft's open item).
- Engine: **a `Store::open` whose probe fails reports `DurabilityUnknown {
  op: Probe }`** (create and directory mode keep `Io`). On macOS the probe's flush check is the first flush after
  a dead owner, like the drain after it. A read-only open's stays `Io`.
- Platforms: **creating a directory flushes its parent also when the
  directory already exists**, on every backend. An earlier attempt may
  have died before the flush, and its retry used to skip it.
  - The parent flushed is the one that holds the entry: `..` of the
    opened directory on Linux and macOS. On Windows it is the absolute
    path's parent, following reparse points, opened with
    `FILE_ADD_SUBDIRECTORY` only.
  - Linux syncs the file system where the caller may not read the
    parent; macOS flushes the directory itself.
  - A directory the call made is removed again if its flush fails.
  - An existing directory on a volume that cannot flush a directory (SMB,
    WSL shares; on macOS, one that has not accepted `F_FULLFSYNC`, or a
    read-only volume) still opens.
  - On Windows an existing directory whose parent cannot be opened for
    the flush, or is write-protected, still opens: a directory left there
    by an attempt that died may have an entry that is not durable.
- Reasons: `FullFlushUnsupported` now reads "the full-flush primitive
  (macOS F_FULLFSYNC) is not supported, or was not checked"; the report
  prints `internal`.
- Performance: **an operation on an idle inline queue is performed at
  once** (G1 P1). On Linux's synchronous tier, the queue makes each system
  call inside `submit`; the engine now calls it directly
  (`Queue::performs`, `Queue::perform`, defaults: never) when the lane
  holds nothing, with no op-table row, ready ring or completion buffer:
  the same system call, checks, faults and outcome, the lane's busy mark
  published for the duration (a hung device stays visible to
  `Store::oldest_outstanding`). With fewer instructions around it (a
  one-piece write's stream holds no spare-buffer array; the write's piece
  size computed once, at open; a clean lane cleared at once), one QD1
  4 KiB durable write runs 3,547 user-space instructions, from 5,805
  (callgrind; the raw `pwritev2` + `fdatasync` loop: 2,026): on an AMD
  EPYC 7763 its p50 is now about 1-1.8 µs over the raw primitive, from
  2-4 µs; on newer CPUs within noise of it. A write of several pieces on
  such a queue stops at its first failure. Simulator:
  `SimConfig::inline` (default false; `STORE_IO_SIM_INLINE` set makes it
  true for the whole suite, which CI and the pre-push check run once more).
- **Breaking: container format 2 is the format** (v0.5 E5 C3, D-112,
  D-116). `Store::create` writes format 2 by default; a writable open of
  a format-1 store (every store made before 0.5) is refused with
  `Unsupported(FormatVersion)` before anything is written, its message
  naming `copy_store` / `store-io copy`; `Store::open_readonly` still
  reads format 1. Move a store with `copy_store(old, new)` (or
  `store-io copy <old> <new>`), then open the new one. Creating format 1
  stays possible through the hidden `StoreOptions::container_format`
  (tests and migration fixtures only). Tests that assumed format 1 are
  pinned to it (its reader) or rewritten for format 2's own rule of the
  same property: a full table (a released entry takes any size), a
  truncated region (growth past it refused, space inside usable), a
  reused extent (the container does not grow); format-2 tests added for a
  full table, an unreadable volume record (a media error, both opens,
  nothing written), an unreadable table page (lost, allocation frozen)
  and a newer volume record refused for writing; `tests/format1.rs`.
  With the flip a default create's takeover of a crashed create's file
  scans up to its table area (about 12.1 MiB, was 256 KiB): a crashed
  create's leftover now counts only where a create writes it, and only
  if its header says so (the volume record's or a page's first copy, at
  some block size), so an image of one in a damaged store's data never
  gets the store truncated.
- Docs (v0.5 E5 C4): format 2 is the format and format-1 stores open
  read-only, with the way to copy them: README, the crate docs,
  `docs/API.md`, `docs/GUIDE.md` (new section 14, "Stores made before
  0.5"), and `docs/FORMAT.md`'s status and versioning (it documents
  format 1; format 2's byte-level spec follows once format 2 is
  complete); the slot capacity and table-page figures are format 2's.

- Engine: **format-2 provisioning and growth beyond capacity fill outside
  the metadata lock** (v0.5 E4 C13, spec §12's "choose and mark"): the
  space is placed and marked allocated (and charged to its tag, or taken
  from the reservation) under the lock, filled, flushed, verified and its
  header written without it, then committed under it, the table page
  taken as it is then (the region live in the same hold of the lock, so
  its name passes to no one else). A reservation's bytes stay counted
  reserved until the commit, so every placement meanwhile still sizes the
  container past them. Meanwhile other provisionings, growths, releases,
  reservations and `space()` run (it counts the marked space in use): a
  1 GiB growth had held `space()` for 253 ms (Windows) and an 8 GiB one
  for 7.4 s (Linux); now it waits at most 1.0 ms behind a 1 GiB growth
  and 3.5 ms behind an 8 GiB one (Windows), 70 ms behind an 8 GiB one
  (Linux; the container's own growth, still under the lock). A provisioning holds its
  name and its table slot until it commits; a failure before the commit
  gives back everything it held, a panic too (after a write was submitted
  the store is poisoned and the space stays held). A failed flush of the
  main handle now poisons the store before another flush may run.
- Engine: **an append region in format 2 that may grow (no `max_size`)
  has a completion ring of the append window's size**, however small it
  is (v0.5 E4 C12): a ring sized for a small region held a region grown
  from 64 KiB to 2 GiB to a tenth of the append rate of one provisioned at
  2 GiB (measured, Windows NVMe, 64 threads); now the same rate. A capped
  region's ring is sized for its cap, a format-1 region's for its size.
  The ring is still made at the first completed append: 32 KiB at the
  default 16 MiB window and 4 KiB blocks for every such region that has
  appended since the open (2 GiB for 65,536 of them; a cap or a smaller
  `append_window` bounds it).
- Engine: `StoreOptions` gains a public field (`region_defaults`), and
  `store_io_sim::SimConfig` two (`valid_data_model`, `runaway_writes`).
  Breaking for a struct literal or pattern that names every field; one
  with `..` is unaffected.
- `store-io-core`: **`ReserveTag` is `#[non_exhaustive]`** and gains
  `RegionLimit`, `Extents` and `Growth` (the reasons a growth beyond
  capacity runs out). Breaking: a `match` on it outside the crate needs a
  wildcard arm.
- Engine: **an append region's completion ring is allocated at its first
  completed append** (or a `resume_at` that moves its tail), not when the
  region is opened, provisioned or recycled: a store of many append
  regions (65,536 in format 2) pays for none until each is used (up to
  8 MiB a region; at the default window, 32 KiB for one of 16 MiB or more
  at 4 KiB blocks). The ring is sized from the region's capacity (v0.5 E4
  C7).
- Engine: **a finished flush wakes only the barriers it covered** (D-125).
  Every finished flush used to wake every waiting barrier, on the leader's
  path, including those needing a later flush; on a virtual machine each
  wake is an interrupt to another processor, and eight blocking writers
  spent 18-20% of their CPU waking and 3.5 context switches per durable
  write. Barriers now sleep by the flush they need: the leader wakes one
  barrier per need it covered, each passes the wake on, and one barrier
  needing the next flush is woken to lead it. Measured with eight writers
  on CI (a diagnostic build, before the shared fallback below was added):
  79k to 92k durable appends a second on null_blk, 43k to 48k on a loop
  device, voluntary context switches 3.5 to 0.1-0.6 per write. A barrier
  whose bucket holds another need, or that may lead on fewer slots than
  the domain has (a metadata write), sleeps on a shared condvar that every
  finished flush wakes. Who to wake is decided under the slot lock and the
  wakes are sent after it is released, so a woken barrier finds the lock
  free instead of blocking on it at once (measured on null_blk: eight
  writers 155k to 168k, sixteen 173k to 213k, voluntary context switches
  1.56 to 1.28 per write, on another runner and run). Receipts, poison and
  the join rule are unchanged. Tests: six wake tests (a covered barrier
  passes the wake on, a jump past several flushes wakes each need, the
  next flush's barrier leads, a barrier sharing a bucket with another need
  is still woken, the next flush is led on the freed slot by a barrier
  that can use it, poison wakes every bucket); the domain tests build with
  two buckets, so the shared fallback runs often; a loom model of three
  barriers of one need (the pass-on); 8 new mutation entries, run on the
  domain's wake tests.
- Engine: **waiting barriers sleep without the slot lock and a finished
  flush wakes each covered need with one call** (D-126). A barrier still
  registers under the lock, then sleeps on a word of its own bed (a
  per-need bucket; the designate, the one barrier that will lead the next
  flush; or a shared word), without the lock: `futex` on Linux,
  `WaitOnAddress` on Windows, a mutex and condvar elsewhere (new
  `store_io_buf::WaitWord`). A leader deregisters and bumps every bed it
  wakes under the lock and wakes each with one call after releasing it;
  a covered barrier returns on reading `done`, never re-taking the lock,
  where before each woken barrier re-took it to pass the wake to the next.
  Measured on CI's loop-device runners at 8, 16 and 64 writers: within
  2-3% of D-125 (that device is not limited by the wake chain); see D-126
  for where the remaining time goes. Receipts, poison and the join rule
  are unchanged. Tests: a stray wake leaves a barrier asleep and
  registered once; the designate leads once for its bucket; a jump past
  more needs than buckets wakes each; a bucket collision on three slots;
  the window's designate; loom models of tickets taken while flushes run,
  a full flush beside the designate, narrow and wide barriers on two
  slots, and outside poison against sleepers; `WaitWord` unit tests and a
  loom model. The held flushes in the domain tests now outlast every
  wait of the test, so a stranded barrier always fails (a mutant of
  D-125's routing survived at random because a held flush released
  itself just in time). 15 mutation entries replace D-125's.
- **Breaking** (`Directory`): a replace takes the directory's `.sio-lock`
  file (created on first use and kept) and fails `Locked`, not waiting,
  while another handle or process replaces there; the caller retries. A
  file system that cannot lock gives `Io(Lock)`. Every writer must be on
  this version for the protection to hold. Object names that could
  resolve to another file are refused in `replace`, `remove` and `read`
  alike: longer than 247 bytes; ending in `.` or a space (`x.`); shaped
  like a Windows short name (`data~1`, `v~1.0`); Windows device names with
  or without an extension (`aux.json`, `con.cfg`); and the directory's
  own `.sio-lock` and `*.sio-tmp`, compared as a case-insensitive file
  system compares names (case folded, ignorable code points dropped).
  Objects written under such names by 0.4 can no longer be read or
  removed through the API. `Error::Locked`'s message now covers
  directories too.
- A store's open and create (the reclaim of an abandoned container
  included) now report a file system that cannot lock as `Io(Lock)`, not
  `Locked` or `AlreadyExists` (another holder still gives those).
- **Breaking:** the flush domain's `barrier` takes the slot and the
  flush's number (`FnMut(usize, u64)`); `barrier_main` leads only on
  slot 0 and `exclusive_main` holds it. `DomainStats` gains
  `peak_in_flight` and `out_of_order`, `StoreReport` gains
  `flushes_in_flight`, and `StoreOptions` gains `flushes_in_flight`.

- **Breaking:** `StoreOptions` gains two hidden fields (the container
  format and a format-2 store's region capacity) while format 2 is
  incomplete; code that builds it without `..StoreOptions::default()`
  must add them.
- **Breaking:** `RegionId` is 64-bit (`from_raw(u64)`, `get() -> u64`),
  for container format 2's ids (`page << 32 | seq`), which this release
  does not create yet. Format 1 ids are
  unchanged in value. Inside the engine every region-to-file offset now
  comes from one place (the region's map of extents, one extent today),
  ready for regions that grow across extents.
- **Breaking** (`store-io-format`): `slot::FORMAT_MAJOR` is gone (now
  `FORMAT_1` and `FORMAT_2`); `SlotFields` gains `format_major` and
  `meta_seq`, `Expect` gains `format_major` and `numbered`, and
  `EncodeError` gains `Format`.
- **Breaking:** `StoreOptions::append_ring` (blocks) is now
  `StoreOptions::append_window` (bytes, default 16 MiB, the same reach as
  before at 4 KiB blocks). In blocks, the reach shrank with the block size:
  at 512 B blocks the old default held only 2 MiB ahead. Renamed rather
  than reinterpreted, so old settings fail to compile instead of silently
  meaning something else. The window is rounded down to a power of two
  blocks, so it never exceeds what was asked; a region smaller than the
  window gets a ring of its own size rounded up, so it never pays for a
  large ring and never limits its own appends.
- `store-io-buf`: **the buffer pool hands out the most recently returned
  buffer first.** Each size class's free list is now a lock-free stack
  (`IndexStack`, new and public) in place of a first-in-first-out queue,
  so the next operation reuses a buffer that is still in the CPU's caches.
  First-in-first-out rotated through every buffer of a class: 1 MiB appends
  kept 8 deep at memory speed ran 7-10% slower that way (64 buffers
  rotating against 9, measured on CI). It also keeps fewer buffers
  resident: only about as many as are in use at once are ever touched.
  Allocation-free and blocking-free as before; `IndexQueue` stays public.
  A class now holds at most 16,777,215 buffers
  (`IndexStack::MAX_CAPACITY`; the head word keeps a 40-bit tag against
  ABA), and a larger count is a configuration error.
- Tests: the loom models of `store-io-buf` no longer yield in their retry
  loops. Loom never offers a thread a value it read before yielding, so a
  stale read on a retry was never tried: without a preemption bound, a
  missing release on the stack's push survived. Mutation entries can now
  run under loom (`dev/tools/mutate.py`, bounded as the CI loom job is);
  five new ones cover the stack's tag and memory orders and the queue's
  publish. `store-io-buf` changes now trigger the mutation workflow.
- Harness: G2 (the barrier alone against the raw flush alone, p50 and
  p99) is measured in 20 alternated rounds and judged as G1 is, instead of
  comparing two windows measured one after the other (a virtual machine's
  flush drifts between windows by more than the gate).
- Roadmap: 1.0 is the stable API and container format, proven on the
  hardware available; power-cut certification and the power-safe
  reference measurements move to 1.x (they add evidence without changing
  the API or the format).
- CI: every job of the CI workflow has a time limit (20 to 60 minutes,
  well above its usual run; the mutation workflow already had one), so a
  hung test fails its job instead of running for hours.
- CI: a failed `apt-get update` (one package source refusing, as
  packages.microsoft.com once did) no longer stops the packages from
  installing from the lists it did fetch; a failed install still fails the
  step. The io-wq gate now says when fio is missing or its control run
  failed, instead of reporting that it cannot see io-wq threads.

### Fixed

- Engine: **a release whose commit was durable could still fail** (since
  0.3.0): when the queue for its Released header write could not be
  prepared (an operation abandoned on it, whose wait then failed), the
  release returned `Io` although the region table no longer listed the
  region. Once the commit is durable a release now fails only on a
  poisoned store (a header write that failed after submission); any
  earlier failure of the header write is a success, as a refused one
  already was.
- Probe: **a device reached over a network was classed like a local
  drive.** On Linux an NVMe namespace over fabrics (TCP, RDMA, Fibre
  Channel, loop) was reported as a local NVMe bus, and could be
  `FlushRequired`, or power-safe from the remote target's Identify data,
  with an untorn unit read from it; an iSCSI, SRP or Fibre Channel SCSI
  disk was a local SCSI disk, and NBD, RBD, RNBD, DRBD and AoE devices
  had an unknown bus (raising nothing), as did ublk, DASD, PowerFlex and
  Portworx devices; on Windows an iSCSI disk was a local SCSI disk and a
  Fibre Channel one had an unknown bus. Such a device is now `Bus::Remote`, `Unverified` with
  the new reason `RemoteTarget`. An NVMe namespace is local only when
  every controller's transport is known to be (`pcie`, or Apple
  silicon's `apple-nvme`), each controller of a multipath subsystem
  counted; one that cannot be read leaves the bus unknown, and its
  Identify and SMART data are not used. A multipath namespace's
  controller is now one of the subsystem's (its char node), not the
  subsystem.
- Probe (Windows): **a Storage Spaces disk was classed as a hypervisor's
  virtual disk.** It is now a pool layer (`StackLayer::Pool`) over an
  unknown bus, `Unverified` with the new reason `StoragePool`.
- Probe (Windows): **Identify Namespace answers were used whatever
  namespace they described.** The query names namespace 1; its answer is
  now used only when the namespace is exactly the disk's size, else no
  atomic-write evidence is used (AWUPF included, so no untorn unit) and
  the LBA size is the class driver's.
- Probe (Windows): **the namespace atomic fields' valid bit was read from
  the wrong bit** (NSFEAT bit 3, UIDREUSE, instead of bit 1, NSABP): a
  drive's NAWUPF, NABSPF and NABO were ignored, or used when not valid.
- Probe (Linux): **a null_blk device was a device of unknown bus**, so
  it could be `FlushRequired`; it keeps data in memory or nowhere, and is
  now a RAM device (`Unsafe`).
- Tests: **mutants 638 and 641 had lost their killing tests** when the
  direct single-chunk write (P4b) moved 4 KiB writes off the pump; the
  inline tests now also refuse and cut short a write of three pieces.
- Engine: **a scan's visitor that called the store could deadlock**
  (found 2026-10-19). The visitor ran while the scan held a shared queue,
  which every other call may wait for: with `queues: 1` any call from the
  visitor waited on itself, and a provisioning or release holding the
  metadata lock waited for a queue that scans held. The visitor now never
  runs while the scan holds a shared queue: on one, the scan collects its
  reads in flight and puts the queue back before delivering, and a
  bisection's items are held back until it has; on a parallel lane, which
  no one waits for, reads are delivered as they arrive. A visitor may now
  read, write and provision (not recycle or release the region it scans).
- Engine: **an append waiting for room in its window held a shared queue**
  while it waited. When the appends ahead were a `Submitter`'s, which
  complete only when its owner reaps them, an owner that first needed a
  queue (any read, write or provisioning; one queue is enough) waited for
  the append, which waited for the owner; every metadata change then
  waited too. `AppendRegion::append` and `AppendBatch::write` now put the
  queue back while they wait and take one again after.
- Tests: **mutants 558 and 559 had lost their only killing test** when
  D-132 rerouted cut-short entries. A new test makes an entry fail the
  entry checks for a fault of its own; both are killed again.
- Tools: a mutant whose build times out is now invalid, not caught.
- Engine: **a region cut short by a shorter container made the regions
  inside its span read-only, and could not be repaired** (D-132, found by
  the real-kernel crash replay). A region grown beyond its capacity can
  span others; cut short, its header was not read and its whole span was
  taken for what it may have written, so the regions inside it came out
  possibly superseded and `repair_unavailable` refused it
  (`NotWritten(Overlap)`). Its header is now judged alone (spec §9 step
  4): only its own extents count, and the repair goes through.
- Engine: a `Submitter` operation split at a run's end now checks, in
  release builds too, that every piece moves it on (a split that did not,
  only through a bug, re-issued writes for ever).
- Engine: an operation split at a run's end (a `Submitter` read or
  write, a buffered write, `read_at`, a scan) that reached past the data's
  end, which only a bounds-check bug could cause, went on as empty pieces
  for ever; every split now refuses an empty piece, in release builds too
  (`RegionMap::run_left`).
- Engine: **a release stopped deallocating at the first extent that
  failed.** The rest of the region's data stayed allocated (on Windows,
  where a failed trim is no error, silently). Every extent is now tried;
  off Windows the first failure is still returned, after the last extent.
  (Every region has one extent until format 2's growth.)
- Engine: **a panic between a `Submitter` append's reservation and its
  submission left a hole that a later barrier waited on.** Nothing
  poisoned the store until the submitter was dropped, so a durable append
  past the hole on another thread waited until then. The reservation is
  now held under a guard that poisons and wakes every waiter at once.
- Engine: **a `Submitter`'s durable writes could each get their own flush.**
  Completions collected together asked for their flushes one by one, so a
  flush thread quick enough to start between two asks flushed for each in
  turn (64 flushes for 64 writes in one macOS test run). Every completion of
  a pass is now processed before any flush is asked for, so one flush can
  cover them all. With a 1 ms pause after each ask, the old order took 64
  flushes for 64 writes and the new one 7 or 8.
- `store-io-core`: the out-of-space and media-error checks matched Linux
  error numbers on every system. On macOS, 61 and 74 (ECONNREFUSED,
  EPROGUNAVAIL) would have counted as media errors, EBADMSG (94) would
  not, and EDQUOT is 69, not 122. Each system's numbers are now matched
  against its own; on systems other than Linux and macOS only the numbers
  every Unix shares count (no change on Linux or Windows).
- Engine: **`AppendRegion::resume_at` could mark unflushed bytes
  durable.** Called after an append that was not yet durable, it raised
  the durable point past that append, so a later sync of it returned a
  receipt without flushing, and a power failure lost the bytes. It now
  moves the durable point only when everything appended in this open is
  already durable (otherwise the next flush covers both), and it is
  refused on a poisoned store. The same held for a forced region's
  flushed prefix on a power-safe store (D-102): its sync could claim
  `data_synced` without a flush.
- Engine: **two lost wakeups in the append frontier.** A writer waiting
  for room in a full ring took its snapshot of the completed prefix after
  the refusal, so when every append in flight finished in between it
  waited for a prefix nothing would reach (the last writer of a burst
  could hang forever). And a completion read the waiter count with a
  plain load after publishing the prefix, which may miss a waiter that in
  turn misses the prefix (store buffering), losing the last wake of a
  waiting append or sync. Both fixed and modelled under loom. A waiter
  woken after the store was poisoned now never reserves. And an append
  racing a `resume_at` (between its moves of the tail and of the
  prefix) could be left stranded, or a writer waiting for room left
  unwoken: `resume_at` now advances and wakes as a completion does. A
  `resume_at` to the current tail could also move the completed prefix
  back below an append that had just completed there, hanging every later
  sync; it now moves the prefix only forward from the old tail.
- Engine: **directory replaces from two handles could clobber each
  other.** Every replace of an object used the same temporary name, and
  nothing kept two handles (or processes) on one directory apart: one
  could rename the other's half-written temporary file over the object,
  report success, and leave it empty after a crash. A replace now holds an
  exclusive lock on the directory's `.sio-lock` file; another handle's
  replace fails `Locked` with nothing written. A handle poisoned while a
  replace ran (by a failed `sync`, say) no longer commits it when the
  poison is seen at the commit point, and is checked again once the
  handle's own change lock is held.
- Engine: directory object names that could resolve to another file were
  accepted: the directory's own (`.sio-lock`, `*.sio-tmp`, in any case,
  Unicode case folding included, and with ignorable code points such as
  U+200C inside, which HFS+ and Linux case-folding directories drop),
  names that fold that way to `.`, `..` or nothing,
  their Windows short names
  (`SIO-LO~1`), names ending in `.` or a space (`x.` read `x`; `...` is
  the directory), Windows device names (`NUL`, `COM1`, which poisoned the
  handle at the rename), and names longer than 247 bytes (readable but
  never replaceable). `replace("x")` could delete an object named
  `x.sio-tmp`, and a replace of `SIO-LO~1` could replace the lock file,
  splitting the writers. All are now refused (`NotWritten(InvalidName)`)
  in `replace`, `remove` and `read`, alike on every platform.
- `store-io-buf`: a pool with more than 65,536 size classes recorded a
  buffer's class in 16 bits, so a buffer of the last class returned to
  class 0's free list and a held slot could be handed out twice (unsound
  from safe code; no store or directory builds such a pool). Refused now.
- `store-io`: concurrent `probe` calls on one directory shared one
  temporary file name; each call now uses its own.

---

## [0.4.1] - 2026-10-20

A patch release for one defect, present since 0.3.0: a region release
running at the same time as a provisioning on another thread could destroy
the new region's data. The on-disk format and the public API are
unchanged. See `docs/release/v0.4.1.md`.

### Fixed

- `store-io-engine`: **a release could destroy a region provisioned during
  it.** `release` marked the region released in the table, then let go of
  the store's metadata lock before writing the region's Released header and
  deallocating its data area. A provisioning on another thread in that
  window could reuse the extent (a released extent of exactly the same
  length is reused) and commit a new region there; the release's late
  writes then landed in it: the deallocation through its data, including
  bytes it had already given durable receipts for, and the header write
  over one of its header slots (which could leave the new region
  unavailable at the next open). Present since 0.3.0; needs a release and
  a provisioning of the same extent length on another thread, reaching
  placement between the release's table update and its deallocation. The release now holds the lock until its
  space is deallocated. Tests: the lock is held while the space is
  deallocated (deterministic, through a simulator hook); a region placed in
  just-released space keeps its durable bytes across a reopen. Mutation
  entry killed. Found in the v0.5 design review.
- Harness: G6 stamps only the ends of each block inside its timed loop (a
  full stamp was a memory pass per MiB that fio never makes, which a fast
  runner exposed), and W3's store-io regions are sized for 100,000 commits
  a second (a fast device's warm-up exhausted them).

---

## [0.4.0] - 2026-10-19

io_uring on Linux, through store-io's own binding, and the engine layer: a
`Submitter` keeps many reads and writes in flight from one thread with the
same integrity rules as the blocking calls, which are now built on it. A
0.3.1 store opens with 0.4.0 (the on-disk format is unchanged; one check is
stricter: the volume record's reserved bytes must be zero). See
`docs/release/v0.4.0.md`.

### Added

- `store-io-posix`: **io_uring on Linux**, through store-io's own binding
  (no third-party io_uring crate). Reads and writes complete
  asynchronously, many in flight from one thread; nothing ever runs on the
  kernel's worker threads (what cannot be done without blocking is finished
  by one ordinary system call, and counted). Engine submitters get rings
  only their thread may use; the blocking API's parallel lanes get shared
  rings, and its single operations run inline (one system call), which is
  faster for an operation the caller waits for at once.
- `StoreOptions::linux_tier` (`Auto`, `Sync`, `Uring`): `Auto`, the
  default, uses io_uring where the kernel accepts store-io's rings, else
  the synchronous tier. `StoreReport::io` names the interface and why it
  was chosen. Other systems ignore the option.
- `store_io::io_uring_fallbacks()` (Linux; also `store_io_posix::`): operations the io_uring tier
  finished with a blocking call (never a failure; a measure of how often
  the asynchronous path was not taken).
- `StoreOptions::register_file` (Linux io_uring, D-078): a `Submitter`'s
  ring registers a read-only twin of the store's container (a second open
  file description) as a direct descriptor, and reads use it. Writes stay
  on the store's own description, so a dead owner's write in flight keeps
  the store locked until it lands (lock fencing), while the ring's own
  reference never holds the lock. Best effort;
  `Store::io_path()` reports what each ring got. On by default (G3d, CI on
  a memory-backed device: reads 1.03x to 1.08x of an unregistered ring;
  writes take the unregistered path). `Platform::queue_registered` is the
  backend hook; `store_io_posix::Registration` what a queue registered.
  Buffers are never registered, and every ring refuses the fixed-buffer
  opcodes (D-107): a read into a registered buffer never completes on at
  least Linux 6.5.0 and 6.6.0 (found by the CI kernel matrix), and no
  probe tells the kernels apart.
- `Store::io_path()`: the kernel interface in use now, with every queue made
  since create or open counted (`StoreReport::io` is the snapshot at open).
- `Store::open_readonly_with` (explicit options for a read-only open);
  `Op::Queue` for a failed queue setup (it was reported as `Open`).
- CI checks of the io_uring tier, each failing closed when it cannot run:
  - **Crash replay.** `dm-log-writes` records every write, flush and FUA
    of a workload on ext4 and XFS. The log is replayed to every prefix, and
    to subsets of the writes cached before each flush (all of them for runs
    of up to six writes, sampled beyond), and store-io must recover a
    consistent store with every receipted record intact.
  - **Kernel matrix.** The test suites run in VMs on Linux 5.15, 6.1 and
    6.6.
  - **No kernel worker threads.** A gate samples io-wq workers under load
    (`dev/tools/iowq-gate.sh`), with a fio control that must create them.
  - **Idle.** For 60 s an idle store makes no system calls, no I/O and no
    timer wakeups, on both tiers (`tests/idle.rs`).
  - **Hot path.** A submitter's steady-state loop makes no futex call and
    no timed wait, checked with `strace` (`tests/hotpath.rs`,
    `dev/tools/hotpath-check.py`).
- Harness: `gates` runs the ROADMAP's performance gate table: the
  workloads, fio controls, CPU efficiency, allocation counts and QoS under
  a background writer. Each row is judged PASS, NOT RESOLVABLE (inside the
  machine's own run-to-run spread), FAIL, REPORTED (the table asks for a
  report) or ELSEWHERE (another check measures it). Every store-io,
  raw and fsys measurement reads back a sample of what it wrote and
  compares it; a measurement that failed, or whose check did not pass,
  never feeds a verdict. CPU efficiency counts each side's whole process
  (fio's own figure leaves out the completion thread of its Windows
  engine). G1 alternates store-io and the raw primitive in short rounds
  and judges the worse of the median per-round difference and the pooled
  one (a virtual machine's flush latency drifts by more than the gate
  between long windows). A CI job runs the gates on a memory-backed device
  and fails on any FAIL.
- `store-io-engine`: the engine-layer **`Submitter`** (D-065, D-080, D-098),
  from `Store::submitter(SubmitterConfig)`. One thread keeps many appends,
  page writes and reads in flight without blocking, from the store's pooled
  buffers (`take_buf`) with no copy; `reap` and `wait` hand back
  `Completion`s, each with its tag, its buffer and `Done::Written(Written)`
  (the `WriteTicket`) or `Done::Read`. The completion types are in
  `store_io_engine::completion`; the facade exports `store_io::Submitter`
  and a `store_io::submit` module (`SubmitterConfig`, `MAX_DEPTH`,
  `Completion`, `Completions`, `Done`, `Written`, `Rejected`, `WriteMode`,
  `IoBuf`, `Wake`, and `Waker`, the native `SubmitterWaker`).
  - **Same rules as the blocking calls, per operation.** An append's
    position is final at submission; its ticket is minted only when its
    completion shows every byte written, and only then does the region's
    completed prefix move past it. A write that fails or transfers short
    after it was issued is `DurabilityUnknown` and poisons the store. Each
    operation holds its region open until its completion is processed, so
    recycle and release wait for it, and an operation on a recycled
    generation is refused (`StaleGeneration`). Another store's region
    (`ForeignPosition`) or buffer (`ForeignBuffer`) is refused before
    anything is reserved.
  - **Never blocks on submission.** A full submitter (`depth` operations
    submitted and not yet taken back, at most 4096) refuses with `Rejected`
    (`QueueFull`), buffer returned, nothing reserved. Nothing allocates
    after creation; the oldest operation is tracked in amortised O(1). On the
    Linux synchronous tier the operations run on the submit pool (D-096);
    on Windows on IOCP.
  - **Drop waits** for every operation in flight, untimed, before releasing
    anything the device may still touch; `Store::oldest_outstanding` now
    also reports a submitter's oldest unprocessed operation, for a watchdog.
  - A thread must process its own submitter's operations on a region before
    it recycles or releases that region, or syncs or appends far past them
    (documented on `Submitter`, `recycle` and `release`). Buffers come from
    the store's pool, shared with its blocking calls.
  - **Durable writes and barriers (D-099).** `append` and `write` now take
    a `WriteMode`: with `Durable`, the completion comes back only once the
    write is durable, with a receipt (`Written::receipt`).
    - **Receipt kinds.** A durable append whose region was complete up to
      its end when it completed gets a prefix receipt (new
      `DurableReceipt::is_prefix`: every byte before `durable_through` is
      durable, as from `sync_through`, and the region's `durable_through`
      advances); otherwise, and for `barrier(&ticket)` and page writes, the
      receipt covers the write's own range. `durable_through`'s docs now
      describe both kinds.
    - **Barriers.** `barrier(&ticket)` completes with `Done::Synced` (a
      receipt for that write), `barrier_all` with `Done::Flushed` (every
      write completed in the store before it is durable). They take a place
      in the submitter's depth; `barrier` is refused `ForeignPosition`,
      `StaleGeneration`, `NotReady` (released region), `QueueFull` or
      `ReadOnly`, `barrier_all` `QueueFull` or `ReadOnly`.
    - **The flush thread.** On a flush-required store, `store-io-flush`
      (one per store, started by the first request, parked with no timer
      when idle) leads or joins the same shared flushes as the blocking
      barriers, and wakes a submitter once per batch, only if it is
      blocked. A barrier already covered by a finished flush completes at
      once. Read-only stores start no thread; power-safe ones only
      when a region forces data sync (D-102). None of these
      calls blocks, unless the OS refused the thread: the flush then runs on
      the calling thread.
    - **Failures.** A receipt is only ever handed back after a flush issued
      after the write completed has succeeded. A failed flush poisons; the
      writes it was for complete `DurabilityUnknown` (with the write's
      region and range) or `Poisoned`, except one an earlier flush already
      covered, which keeps its receipt. On a poisoned store, power-safe or
      not, durable writes and barriers complete `Poisoned`.
    - **Lifecycle.** A durable write keeps its region open until its flush:
      recycle and release wait for it (reap or wait until its completion is
      handed back). Dropping a submitter waits for its pending flushes.
    - **Waker.** `Submitter::waker` returns a `SubmitterWaker` (also
      `store_io::submit::Waker`), which ends a wait for I/O or for a flush;
      `wait` returns early only on that waker.
  - **Large single operations (D-101).** `StoreOptions::max_write`
    (default 4 MiB, rounded up to a power of two, at most 1 GiB) and
    `large_buffers` (default 8): when `max_write` is above `max_io`, the
    pool holds that many buffers of `max_write` bytes, used by submitters
    only, and a submitter writes or reads up to `max_write` from one of them
    as one OS operation (`Submitter::max_buf`). The defaults add 32 MiB to
    each store's pool (Windows charges the whole pool to the commit limit at
    creation; a buffer becomes resident when first used). The blocking calls
    keep their `max_io` pieces and never take the large buffers.
    `StoreOptions` gains two public fields (struct literals without
    `..StoreOptions::default()` must add them). `max_io` is now also capped
    at 1 GiB.
  - **Forced data sync per region (D-102, G7).**
    `set_force_data_sync` and `force_data_sync` on `AppendRegion`,
    `PageRegion` and `Slot`: every barrier on that region issues the OS data
    sync, even on a power-safe store, where barriers are otherwise free:
    batches, `sync_through`, durable writes, slot commits, submitter durable
    writes and barriers on it, and `Submitter::barrier_all` while any region
    forces it. A device trusted as power-safe that still reports a volatile
    write cache has that cache flushed (a device with none has nothing to
    flush; on Windows power-safe writes are flushed already, so forcing adds
    one). A runtime option shared by every handle and generation of the
    region, never stored: set it again after each open. New
    `DurableReceipt::data_synced`: whether a data sync issued after the
    covered writes completed has succeeded (always on flush-required stores;
    on power-safe stores for forced regions; false means not guaranteed). A
    forced region's receipts carry a real flush number, so they cover only
    writes completed before it. `AppendFrontier::synced` and `publish_synced`: the
    contiguous prefix a data sync made durable.
  - Vectored writes (gathering separately filled buffers into one
    operation) are deferred (D-101).
- `store-io-buf`: `BufPool::owns`, whether a buffer came from that pool.
- `store-io-core`: `NotWrittenCause::ForeignBuffer`.
- `store-io-engine`: `Store::unavailable_regions()`, `UnavailableRegion` and
  `Unavailable`; `StoreReport::unavailable` (also in its `Display`).
- `store-io-core`: `CorruptionKind::Truncated` (the container is shorter than
  its metadata says).
- `store-io-sim`: `FaultPlan::fail_read`, which fails the n-th read with a
  chosen raw code.
- `store-io-platform`: `Platform::lock_shared`, the reader form of the ownership lock, implemented by every backend. Outside implementers of `Platform` must add it.
- `store-io-conformance`: a check that readers share the lock on read-only handles and exclude the owner.
- `store-io-sim`: `FaultPlan::fail_wait` (the n-th queue wait fails with a
  chosen raw code, leaving its operations in flight) and `World::waits`.
- `store-io-sim`: `FaultPlan::read_only_media` (every read-write open fails with EROFS) and `World::faults`. The simulator's exclusive lock now refuses a read-only handle with EBADF, as Linux does.
- `store-io-sim`: `FaultPlan::dir_sync_unsupported` (every directory flush
  fails as unsupported) and `FaultPlan::fail_set_len` (the n-th `set_len`
  fails).
- The observer (feature `observe`, off by default; D-094). `Store::observe()`
  returns exact event counters and sampled per-stage latency histograms
  (log2 buckets with nearest-rank quantiles). Off, every hook compiles away
  (0 ns). On, per durable write: about 9 ns on one thread, 10 to 12 ns on
  four, 15 ns with all 16 cores busy (Windows; Linux under WSL2 about 8, 9.5
  to 10.5, 14.4 to 15.8) [measured, harness `observe-cost`, median of 3 runs,
  on a busy machine]. Counts are exact. Each observer has one block per CPU
  (rounded up to a power of two, 16 to 256); that many live threads own one
  each and update it without locked instructions, and further threads
  spread over as many shared blocks with atomic adds (still exact). No
  allocation
  after creation, no timer, no thread, no dependency. The facade and the
  engine pass the feature through to `store-io-core`, and the facade
  re-exports `store_io::observe`.
- `store-io-engine`: `Store::oldest_outstanding()` and `Outstanding` (D-084,
  D-095): the age of the oldest operation still in flight on the store's
  shared queues, and whether it is a device flush, for a watchdog the caller
  owns. The I/O path pays only a busy mark per queue, on a cache line of its
  own (plain stores by the queue's holder: when it is taken, at each
  completion, when it is released); the query reads the clock, so the age
  counts from the first query that saw the operation and restarts at each
  completion (a long job that keeps progressing never looks hung). Covers the
  shared queues and the flush lane.
- `store-io-platform`: `Platform::monotonic_ms`, a coarse monotonic clock
  read only by queries (`GetTickCount64` on Windows,
  `CLOCK_MONOTONIC_COARSE` on Linux; the simulator's clock moves only when a
  test advances it). Outside implementers of `Platform` must add it.
- `store-io-engine`: `Store::poisoned()` reports the failure that poisoned
  the store, if any.
- `store-io-platform`: `QueueConfig::parallel`, a hint that the caller
  submits several independent operations before it waits, and
  `QueueConfig::pool_threads`, the size of a backend's shared worker pool if
  that queue starts it (D-096); `Queue::workers` (default `None`). Code that
  builds a `QueueConfig` with a struct literal must add the fields
  (`..QueueConfig::default()`).
- `store-io-posix`: the submit pool (D-051, D-096). A parallel queue runs its
  operations concurrently on worker threads shared by every store on the
  platform: started by the first parallel queue (default one per CPU, at most
  32; never more than 256), parked with no timer while idle, and stopped when
  the platform and its last queue are gone. Nothing is allocated per
  operation. Operations complete in any order; a pooled queue never waits for
  more than is in flight. Its drop waits for every operation still running:
  when it returns none can land later and every buffer is back in its pool.
  Each job holds the file's descriptor (`PosixFile` now keeps it in an
  `Arc`), so the descriptor stays open, and its number unused, until the
  job's system call returns. Workers block every signal except those the
  kernel forces on the thread that caused them (faults, traps, seccomp's
  `SIGSYS`), so a process's handlers for any other signal never run on
  them. No signal the calling thread blocked is ever unblocked, even
  briefly, and its mask is restored exactly after the spawn. A worker panic
  aborts the process rather than leave a queue waiting forever. Do not use a
  pooled queue in a child after `fork()`. `PosixPlatform::pool_threads` and
  `Queue::workers` report the size. Queues without the hint are unchanged:
  every operation stays on the calling thread.
- `store-io-engine`: page batches of more than one write, and reads and
  scans larger than one buffer, run on parallel lanes (D-096): on the Linux
  synchronous tier through the submit pool, elsewhere on the backend's own
  asynchronous queues. The lanes are created by the first such call. A
  one-write batch, every single write (of any size), a read or scan of one
  buffer, barriers and slot commits stay on the caller's thread. When every
  parallel lane is busy, a call takes a shared lane instead of waiting for
  a parallel one. If the pool cannot start, the store uses its shared lanes
  from then on. New `StoreOptions::t3_pool_threads` (0 = one per CPU, at
  most 32) and `Store::submit_pool_threads()`. `StoreOptions` gains a field,
  so code that builds one with a struct literal must add it.
  `oldest_outstanding` covers the parallel lanes. The scan docs now state
  that a visitor calling into the same store can wait forever with few
  queues and several such scans; collect, then act after the scan. Measured
  on Linux (WSL2 ext4 on a virtual disk, harness W4, N random 4 KiB pages +
  one barrier per commit, median of 3 runs alternating with the previous
  build): 1.45x the serial path at N = 16, 2.7x at 64, 4.7x at 256 (37,698
  pages/s against 8,030; commit p50 6.7 ms against 31 ms); N = 1 and lone
  durable writes (W1) unchanged, both equal to the raw `pwritev2` +
  `fdatasync` floor [measured].
- Harness: W5 measures sequential appends and raw writes of 2 and 8 MiB per
  call as well as 1 MiB.
- `store-io-platform`: queue wakers (D-083). `Queue::waker()` returns a
  `Send + Sync + Clone` handle (trait `Wake`) another thread uses to end the
  queue's current or next `wait`, which may then return having added
  nothing; a wake never creates, loses or repeats a completion.
  `QueueConfig::owner` (`Owner::Shared`, the default, or `Owner::Thread`)
  says who uses a queue. Outside implementers of `Queue` must add the
  `Waker` type and `waker()`; code that builds a `QueueConfig` with a struct
  literal must add `owner` (`..QueueConfig::default()`).
  - Linux (`PosixWaker`): a pooled queue's wait ends on the wake; an inline
    queue never blocks, so its waker does nothing.
  - Windows (`WinWaker`): a completion packet with no `OVERLAPPED` posted to
    the queue's port, at most one at a time, which the queue never reports
    as a completion; every wait spends any wake packet still posted before
    it returns, so idle wakes do not pile up, and a wake ends at most one
    wait, the current or the next. The port lives as long as any waker.
  - Simulator (`SimWaker`): a flag the next wait sees.
  - Tests: on every backend a wake never creates, loses or repeats a
    completion (conformance, inline and parallel queues). Loom shows a wake
    ends a blocked wait on the Linux pool's inbox; on NTFS, a thousand idle
    wakes leave no stale packet and a wake is never counted as a
    completion.
- `store-io-platform`: `Queue::wait` states that it never waits for more than
  is in flight (every backend already behaved so).
- `store-io-engine`: a store's queues are dropped before its file and
  ownership lock, so no queued operation can outlive the lock.
- Conformance: a parallel queue completes every operation once with its
  buffer, makes durable writes and flushes, refuses when full, and returns
  every buffer when dropped with operations in flight (on every backend).
- Tests: a mutation-list entry may name the packages whose tests must kill
  it; entries for Linux-only packages run in the Linux CI and are reported as
  skipped elsewhere. Five entries guard the pooled queue's drop and depth,
  the workers' signal mask (blocked, with the fault signals open) and the
  restored caller's mask; one more guards that each parallel lane owns its
  busy mark, and ten that every queue user starts on an empty queue and
  that an abandoned operation is never reported as done nor as a media
  verdict, two that an abandoned provisioning write never makes a region
  ready or reads as "out of space". The list has 89 mutations, all
  caught.
- Tests: a large append whose pieces complete out of order (with buffers
  reused for later pieces) lands every byte; a piece failing at any point
  poisons and returns every buffer.
- Tests: loom models the submit pool's job queue and inbox handoffs, with
  stray wakeups, and the smallest (one-worker) pool.
- Harness: `observe-cost` measures what the observer adds per durable write.
- `store-io-engine`: `DomainStats::already_durable`, which counts the receipts
  `AppendRegion::sync_through` returned without a barrier because the ticket
  was already durable (SIO-TYP-02: a barrier is never a silent no-op).
  `DomainStats` gains a field, so code that builds one with a struct literal
  must add it.
- Tests: on NTFS, ext4 and XFS, releasing a region leaves the regions on
  either side, the slots and the table intact, before and after a reopen; on
  Windows the container keeps its length and does not become sparse.
- Fuzz targets (`fuzz/`, cargo-fuzz) with a seed corpus of valid on-disk
  structures, run for 60 s each in CI (job "Fuzz smoke"). Each target checks
  a property, not only the absence of panics:
  - `slot_validate`: validation is deterministic, and an accepted slot is
    exactly what the encoder writes;
  - `pair_torn_update`: after an update torn at any set of 512-byte sectors,
    the A/B pair decides for the old or the new version, never anything else;
  - `meta_decode`: the volume record and region header round-trip;
  - `table_decode`: an accepted table drops no entry, obeys the id, name,
    alignment and overlap rules, and round-trips.
  - `probe_linux` and `probe_windows`: the device probe's parsers (sysfs and
    procfs text, `mountinfo`, `uevent`, NVMe pages; Windows storage
    descriptors, protocol-specific answers, volume structures) on hostile
    input. Both run on Linux: the Windows parsers are pure and now compile on
    every platform, their few SDK constants pinned to `windows-sys` by
    compile-time assertions on Windows.
- Tests: the mutation check now treats any build failure as an invalid
  mutation. Eight listed mutations had never compiled (a `deny(warnings)`
  lint) and were being counted as caught, and three no longer matched the
  code. All are rewritten so they build. Two then survived, exposing real
  test gaps, now closed: a batch append that fails mid-record must leave no
  partial bytes, and reservations, space reports and provisioning must take
  their locks in one order (a concurrency test with a deadline). The list
  then had 67 mutations, all caught.
- `store-io-sim`: `FaultPlan::read_only_media` also refuses creating files
  and directories, renames and unlinks. A targeted `fail_read` takes
  precedence over a bad range. New `World::misaligned_reads`.
- `store-io-format`: the volume record's trailing reserved bytes must be zero
  (every version so far wrote zeros there), so no future field can be read
  and then dropped on rewrite.
- `store-io-platform`: at most one lock (exclusive or shared) per handle,
  documented.
- Conformance: the shared-lock check releases readers one at a time and
  requires the owner to stay excluded while any remains.
- CI: the fuzz job uses a fixed nightly and keeps crash inputs as an
  artifact; the mutation check also runs on pull requests.
- CI: `cargo vet` (job "Security"). Audits are imported from Mozilla, Google,
  the Bytecode Alliance, Embark, ISRG and Zcash; `windows-sys` is trusted
  through its publisher; `libc` and `loom`'s test-only tree are exempted,
  each listed in `supply-chain/config.toml`.
- CI: `deny.toml` is now a crate allowlist. Any crate not listed (today
  `libc`, `windows-sys` and `windows-link` at run time, and `loom`'s tree for
  model checking) fails `cargo deny check`.
- `store-io-core`: `errno::is_unsupported`, which tells "the object cannot do
  this" from "it failed while doing it".
- CI: a mutation check (`dev/tools/mutate.py`, workflow "Mutation"). Every
  listed mutation of a flush, barrier, poison, directory-sync or accounting
  site must be killed by the engine and simulator tests; a survivor, or a
  mutation that does not compile, fails the run.

### Changed

- `store-io-engine`: the blocking calls are built on the engine layer
  (PLANNING R3.3): every operation of a blocking call lives in a row of the
  same op table a `Submitter` uses, matched to its completion by row and
  generation, and every write and read verdict (ticket, append reservation,
  poison, read classification) comes from one place for both.
  - An append whose write the platform refused after its space was reserved
    now poisons the store once, so `Store::poisoned` reports the OS code
    (before, its first cause had none).
  - `Store::oldest_outstanding` reports a queue as busy while an operation is
    in flight on it (before: while it was held), from before the operation is
    submitted (a queue that performs it inside `submit` included); the age
    restarts when the queue's oldest operation completes, so one stuck
    behind newer completions keeps aging.
  - A flush leader wakes waiting followers only when one is registered: a
    lone durable write no longer pays a futex system call per barrier.
  - The observer's `Reads` and `ReadBytes` count reads that completed
    successfully and the bytes they returned (before: some paths counted
    every read whose buffer came back, with the requested length).
- **Linux stores use io_uring by default** (`linux_tier: Auto`). Each
  io_uring queue (a store's parallel lanes, created on first use, and each
  submitter) holds two file descriptors, the ring and an eventfd; a queue
  whose ring the kernel cannot set up for want of resources is synchronous
  instead, and the report counts it. `linux_tier: Sync` uses no io_uring
  (one synchronous system call per operation, as in 0.3; calls with several
  buffers run on the submit pool's threads).
- `StoreReport` is `#[non_exhaustive]`; `StoreOptions` gains `max_write`,
  `large_buffers`, `linux_tier` and `register_file`, and `StoreReport`
  gains `io` and `unavailable`.
- `dev/ROADMAP.md`: the v0.4 section describes the approved scope (the engine
  layer, the io_uring backend with no kernel worker threads, the synchronous
  tier's worker pool, runtime tier selection, IoRing evaluated and not
  adopted) and its exit criteria.

### Fixed

- `store-io-engine`: a flush that panicked left its leader's place taken,
  so every later barrier on the store waited forever. The leader now
  poisons the store (the flush's outcome is unknown) and gives leadership
  back, so later barriers fail at once with `Poisoned`. Test with a
  panicking flush.
- `store-io-win`: every data flush allocated (the status block of
  `NtFlushBuffersFileEx`), so a durable write did too. Each file of a queue
  now keeps one status block and reuses it: a warm blocking durable write
  allocates nothing on Windows either (`tests/allocs.rs`, Linux and
  Windows; gate G8a).
- `store-io-engine`: `release` waited for the region's operations in flight
  while holding the store's metadata lock, so an operation whose holder
  needed that lock before finishing (a scan visitor provisioning a region;
  now also a `Submitter` thread provisioning before it reaps) deadlocked
  with it. It now waits first and takes the lock after. Test with a
  submitter; found in review.
- `store-io-engine`: **operations abandoned on a queue could affect the next
  operation on it.** An operation is abandoned when the wait for it fails (a
  Windows IOCP port can fail a wait; the Linux synchronous queues never do)
  or when a scan's visitor panics with reads in flight (any platform).
  - **Before.** The queue went back to the store with those operations still
    in flight. The next user could take their completions for its own: a
    read could return another read's bytes, a large read could deliver wrong
    ranges, a batch could be acknowledged before its own writes completed,
    and a queue full of abandoned operations refused everything forever.
  - **Now.** Every user of a queue first collects and discards what an
    earlier user abandoned (a completion means the device is done with its
    buffer), so it always starts on an empty queue; on a clean queue that
    is one length check each time a call takes the queue. A queue that
    cannot even be cleared fails the call: with `Io` before any space is
    reserved, or fail-stop inside a metadata update. Tests reproduce each case on the simulator with
    out-of-order completions; each failed before the fix.
- `store-io-engine`: a write refused by a full queue that did not return its
  buffer (a backend breaking its contract) fails the call; before, it was
  skipped and the call could still report every write done.
- `store-io-engine`: a failed wait is a failure of the queue, never a verdict
  on the media.
  - **Before.** Its error code went through the media-error path. A single
    read was reported as `Corruption(MediaError)` and rescanned; at open, a
    slot whose read was abandoned was weighed as unreadable, so the open
    could use the older region table, and a later provisioning overwrote the
    newer one, losing a region. On the shipped backends a wait error has
    never carried a media-class code, so this was seen on the simulator.
  - **Now.** An abandoned operation is its own outcome: a read fails with
    `Io` and its raw code, a write or flush is `DurabilityUnknown` and
    poisons (no receipt), and `create` never reclaims a container it could
    not read. Clearing an earlier caller's abandoned operations happens
    before a call reserves space or submits anything; if it fails, the call
    fails with `Io` and nothing of it happens.
- `store-io-engine`: open no longer drops a region silently when it cannot use it.
  - **Which regions.** A ready table entry whose container is too short, whose header has no valid copy, or whose header holds impossible values, names another region or kind, or says released.
  - **Before.** Such a region was skipped, and a lookup of its name returned `NotFound`, the same answer as for a name that never existed. A caller could take that for a fresh start while the data was still on disk.
  - **Now.** Such regions are reported with the reason, and a lookup returns `Corruption` naming the region.
- `store-io-engine`: a failed region read is reported accurately.
  - **Before.** Every failure was reported as `Corruption(MediaError)` and the raw code was dropped, so an invalid argument, an exhausted resource or a bad handle looked like a failing disk.
  - **Now.** A media error names the exact unreadable range, found by the scan's bisection. Any other failure is `Io` with its raw code and the byte range.
- `store-io-engine`: a read-only open needs no write rights, and readers share the store.
  - **Before.** `open_readonly` opened the container read-write to take the exclusive ownership lock. It failed on a read-only mount, a write-protected file or a backup copy, which is where a recovery tool most needs it, and two readers excluded each other.
  - **Now.** It opens one read-only handle and takes a shared lock on it. Any number of readers can open a store at once; readers and the writer still exclude each other.
- `store-io-engine`: **growing the container could bring a truncated region
  back as healthy.**
  - **Before.** A region cut off by a short container was reported at open,
    but provisioning or reserving afterwards grew the container over its
    missing tail, zero-filled. The next open found the region whole and
    ready, its lost bytes read as zeros; an append region silently ended
    early.
  - **Now.** While such a region exists, growth is refused with
    `Corruption(Truncated)` naming it, and it stays reported.
- `store-io-engine`: **a transient read error at open could roll back
  committed metadata.**
  - **Before.** Any failed slot read (a bad handle, an exhausted resource,
    an invalid request) counted as an unreadable slot. On the region table,
    one such error made the open choose the older table copy, so a region
    provisioned since then was missing (`NotFound`) with no error. On a
    region header, a healthy region was marked unavailable for the session.
  - **Now.** A slot is unreadable only on a media error, a short read or a
    read past the end of the file. Any other failure fails the open with
    `Io` and its code.
- `store-io-engine`: **opening a store could report a healthy store as
  corrupt.** A transient read error (not a media error) while looking for the
  volume record made open skip that location; on a store that had only been
  created, the second copy is still blank, so open returned
  `Corruption(HeaderCrc)`. A caller that recreates a store on corruption
  would have destroyed it. Such an error now fails the open with `Io`.
- `store-io-engine`: when open finds no valid copy of a metadata pair (the
  volume record, the region table) and a read met a media error, it reports
  `Corruption(MediaError)`, not `Corruption(HeaderCrc)`: the error may be
  transient, and "corrupt" invites a caller to recreate the store. This
  covers the search's probe reads and the full slot reads.
- `store-io-engine`: a volume record from a newer format (a payload longer
  than 48 bytes, or a non-zero `features` field) is refused with
  `Unsupported(FormatVersion)` instead of being reported as corruption or
  accepted and rewritten without its extra bytes.
- `store-io-engine`: the bisection of a failed read halves in whole blocks
  while a piece spans several, so every read of a block or more stays
  block-aligned. Before, an odd number of blocks could be split mid-block,
  which a device with large sectors refuses, aborting the scan.
- `store-io-engine`: splitting a failed read below the store block now
  happens only where the probe reported the direct-I/O alignment. A device
  that refuses smaller reads (for example dm-crypt with 4 KiB sectors over a
  512e disk, on a kernel without `STATX_DIOALIGN`) made the scan abort with
  `Io(EINVAL)`; a refused sub-block read is now reported unreadable and the
  scan continues.
- `store-io-engine`: when the rescan that locates a media error fails (a
  short buffer pool, a full queue), the media error is still reported over
  the whole read, not replaced by that failure. The failed read's buffer is
  released before the rescan.
- `store-io-engine`: the flush domain's statistics counters sit on a cache
  line of their own, so counting no longer evicts the line every barrier
  reads.
- `store-io-core`: `errno::is_unsupported` matches each operating system's
  own errno numbers (Linux and macOS number them differently) and is
  documented as valid for flush and sync results only. New
  `errno::is_end_of_file`.
- `store-io-posix`: a malformed `uevent` device name (one ending in `/`) gave
  the probe an empty device name, so it looked up the wrong ext4 options file
  and skipped its fallback to the mount source. The mount options were then
  reported missing (a more cautious class, never a wrong one). Such a name is
  now no answer, and the fallback runs. Found by the new probe fuzz target.
- `store-io-engine`: a media error names the exact failing sector.
  - **Before.** Bisection stopped at the 4 KiB store block, so one bad 512-byte sector cost the caller seven readable ones. A read larger than one buffer named only the whole requested range.
  - **Now.** Scans and reads bisect down to the device's logical block (or the direct-I/O alignment, if larger) where the probe reports it, and every read names the exact unreadable range.
- `store-io-engine`: `Directory` refuses a change it could never make durable before writing anything.
  - **Before.** On a file system that cannot flush directories, `replace` wrote the temporary file and renamed it over the target, then failed on the directory flush. The target had already changed, with no durability.
  - **Now.** `Directory::open` tries a directory flush. If it is unsupported, every `replace` and `remove` returns `Unsupported(DirectoryFlush)`; if it failed otherwise, `Io(SyncDir)`. In both cases nothing is written.
- `store-io-engine`: a failed `set_len` during a `Directory` replace is fail-stop. It returns `DurabilityUnknown` and poisons the handle, as a failed write does; before, the handle stayed usable. The target keeps its old contents.
- `store-io-engine`: the test that a flush leader never waits for a shared queue is now deterministic. It holds the only queue and requires the flush to finish anyway; the old test depended on timing and could pass without the flush lane.

---

## [0.3.1] - 2026-10-12

A patch release for five defects found in 0.3.0 while recording its design
changes. Two could lose acknowledged data and one could hang a store. Upgrade
from 0.3.0; the on-disk format and the public API are unchanged.

### Fixed

- `store-io-engine`: **`Store::create` could truncate a real store.**
  - **The defect.** `create` reused an existing `store.sio` as an unfinished create, emptying it, when three conditions held:
    - the file was unlocked;
    - it was no larger than 256 KiB;
    - its volume record could not be found.
  - **How data could be lost.** The volume record could also be missing for a store that:
    - hit a transient read error;
    - had both volume copies damaged;
    - was written by a newer format;
    - was opened while the buffer pool was empty.
  - Small stores holding slots and small regions fit in 256 KiB, so a caller that answered a failed `open` with `create` could lose every acknowledged byte.
  - **The fix.** `create` now reuses the file only after reading every block in full and finding no slot header whose header CRC verifies. A store, damaged or not, is never touched (`AlreadyExists`). A create that crashed before its metadata was durable is still taken over.
- `store-io-engine`: **release and recycle could lose acknowledged writes, and a slot could read back its previous version after a commit.**
  - **The defect.** After writing a metadata slot durably, store-io read the pair back from the device. That read could fail (for example with an empty buffer pool) or see the new copy unreadable. It was then reported as "not written", or the older copy was kept as current:
    - a failed release or recycle left the region open for writes although the release or recycle was already durable;
    - a slot's `read()` could return the version before a commit that had just returned its receipt.
  - **The fix.** The new state of the pair is now derived from the exact bytes written, validated in memory. Nothing is read back after a durable metadata write.
- `store-io-engine`: **slot commits and barriers could deadlock.**
  - **The defect.** A slot commit, header rewrite, table update or provisioning step kept its I/O queue while waiting for a flush. The thread leading that flush borrowed a queue from the same set, so with every queue held this way the store hung until `Store::poison()`.
  - **The fix.** The flush leader now uses a queue of its own, which no other thread uses, so it never waits for one.
- `store-io-engine`: **a provisioning fill write that failed after submission did not poison the store.**
  - **The defect.** A short write returned `DurabilityUnknown`, and an I/O error returned `Io`, while the store went on accepting writes.
  - **The fix.** Both now poison the store (fail-stop) and return `DurabilityUnknown`. Running out of space is still `NoSpace` and poisons nothing.
- `store-io-engine`: **`AppendRegion::resume_at` on a read-only store could overstate durability.**
  - **The defect.** It moved `durable_through()` with no open-time device flush behind it.
  - **The fix.** It is now refused there with `NotWritten(ReadOnly)`; appends are refused on read-only stores anyway.
- `docs/FORMAT.md` said a file of at most 256 KiB "cannot hold region data". It can, and the create rule above no longer relies on that.

### Changed

- `store-io-engine`: every store opens one more platform queue than
  `StoreOptions::queues`, used only by the thread leading a device flush.
- `store-io-engine`: one device read fewer per metadata commit (slot commit,
  header rewrite, table update, provisioning, writable open).

---

## [0.3.0] - 2026-10-09

The first usable release. Stores, regions, batches, slots, scans,
recycle and release, reservations and directory mode, through a simple API
on Windows (IOCP) and Linux (direct I/O), with durability classes decided
from device evidence, unforgeable receipts and fail-stop poisoning. Verified
on a deterministic simulator with crash enumeration and fault injection,
loom and Miri, a conformance suite on NTFS, ext4 and XFS, a real-kernel
device-error run, and a performance harness against the raw primitive and
fsys.

### Added

- `store-io-format` crate (workspace member): CRC-32C with SSE4.2 and
  AArch64 hardware paths on three interleaved streams, recombined with
  compile-time shift tables, plus a slicing-by-8 fallback; verified against
  the standard check value, the RFC 3720 vectors and a bit-at-a-time
  reference at every tail length and alignment.
- `dev/ROADMAP.md`: architecture phase closed (file map, scenario review,
  requirement traceability, independent critique resolved).
- `dev/TODO.md`: Windows ownership-lock kill test.
- `store-io-format`: bounds-checked little-endian codec; the A/B slot
  header (encode and validate in a fixed order: blank, magic, header CRC,
  version, flags, identity, location, payload CRC); slot-pair winner logic
  (confirmed, unconfirmed, fork, refused, lost; generation-gap and chain-break
  anomalies); volume, region-table and region-header payload codecs with
  overlap, duplicate, alignment and id checks; the keyed fill pattern v1.
  Tests include a slot overwrite torn at every byte boundary (never accepted
  as a mixed version) and every single-bit flip (never accepted).
- `store-io-core` crate: identities (`VolumeId`, `RegionId`, `Generation`);
  durability classes, receipt labels and the reason / missing-evidence
  vocabularies; the error model (`NotWritten` and `DurabilityUnknown` never
  conflated, raw OS codes kept, no payload bytes, at most 64 bytes); errno
  classification by stage; the device evidence model; the pure class
  decision (unsafe and unverified rules, power-safe only on device evidence
  or an exact-model certificate, attestation and labelled override); the
  corrected untorn-unit rule; checked alignment helpers.
- `store-io-buf` crate: page-aligned arena (anonymous `mmap` with
  `MADV_DONTFORK` on Linux, `VirtualAlloc` on Windows, the global allocator
  under Miri); power-of-two size classes with lock-free bounded MPMC free
  lists; owned `IoBuf` that returns to its class on drop and never prints its
  contents; sensitive pools that wipe on return and lock their arena in RAM
  and out of core dumps where the OS allows; `wipe` with volatile writes;
  `CachePadded`.
- `store-io-platform` crate: the completion-shaped I/O boundary. `Platform`
  (metadata operations and queue factory) and `Queue` (`submit`, `reap`,
  `wait`, never with a timeout); `IoOp` owns its buffer and the buffer returns
  in the `Completion` or `Rejected`; validated single-component `FileName`;
  a fixed-capacity `CompletionBuf` that never grows on the hot path.
- `store-io-sim` crate: deterministic simulated platform. One device with a
  volatile write cache; a flush persists exactly the writes that completed
  before it was submitted; FUA and power-safe writes are durable at
  completion; directory entries need a directory sync; operations take
  effect at completion and can complete out of order; crashes keep any
  subset (or a seeded random tearing) of cached writes, invalidate handles
  and release locks; injectable faults (failed writes and flushes, flush
  failure that drops the cache, lying flushes, short, lost and misdirected
  writes, latent sector errors, out of space, page-cache pollution); trace
  hash for same-seed replay checks.
- `store-io-engine` crate: the engine over any platform.
  - Flush domain with the join rule and leader-inline flushing: a lone
    durable write costs one flush; concurrent barriers share flushes with no
    timer or window; a flush is issued only after the barrier's ticket, so it
    covers every write that completed before it; a failed flush poisons the
    device forever and is never retried.
  - Lock-free append frontier: atomic tail reservation, out-of-order
    completion, contiguous completed and durable prefixes; ring-slot
    accesses are acquire-release read-modify-writes so no completion is
    stranded under any memory model (found by loom).
  - `Store`: `create` (exclusive, probed, refused on unsafe or unverified
    devices unless attested or overridden, parent directory synced), `open`
    (ownership lock, drain a dead owner's writes, metadata from A/B slots,
    every ready region verified against its header, owner generation bumped),
    `open_readonly` (no write rights, modifies nothing), provisioning with
    direct-I/O fill, full flush, verification and table flip, never-reused
    region ids, the device report, explicit `poison`.
  - `AppendRegion` (store-chosen positions, blocks never rewritten,
    `NotPositioned` after a reopen until `resume_at`), `PageRegion` (checked
    positions, foreign and stale positions rejected), `Slot` (old or new after
    any crash), unforgeable `RegionPos`, `WriteTicket` and `DurableReceipt`.
  - End-to-end simulator tests: receipts survive every crash subset, fsyncgate
    stays poisoned, slots never mix, power-safe barriers never flush, read-only
    opens change nothing.
- `store-io-win` crate: the Windows backend. Unbuffered overlapped I/O
  reaped from a per-queue I/O completion port (`GetQueuedCompletionStatusEx`,
  waits are infinite or zero, never timed); every queue reopens its own handle
  to a file, so any number of queues share a file and each reaps only its own
  completions; synchronous completions skip the port. A durable write is the
  write followed by the data flush (`NtFlushBuffersFileEx` data-sync on NTFS,
  `FlushFileBuffers` elsewhere), never write-through alone. Rename and delete
  by handle with POSIX semantics; an ownership lock on a sentinel byte;
  allocation with valid-data checks; the probe reads the volume, file system,
  storage stack and, on NVMe, the identify data, write-cache feature and
  health log, all parsed as untrusted bytes. Dropping a queue with I/O in
  flight cancels it and waits for every completion before any buffer is
  released.
- `store-io-posix` crate: the Linux synchronous backend (tier T3).
  `O_DIRECT` handles opened relative to their directory with `openat2`
  (no symlinks, no escaping the directory), or `openat` with `O_NOFOLLOW` on
  older kernels; `pwritev2` / `preadv2`, with `RWF_DSYNC` for a durable write on a
  file and write then `fdatasync` on a raw block device; open-file-description
  locks; `fallocate` with size checks; unwritten and shared extents from
  FIEMAP and resident pages from `cachestat`; the probe reads `statx`
  (direct-I/O and atomic-write limits), the file system and its mount
  options, the block stack from sysfs (device-mapper, MD, loop, virtual
  disks, hypervisor detection) and, where permitted, NVMe identify data.
- `store-io-engine`: the batch layer. `AppendBatch` packs records back to
  back into pooled aligned buffers as they are added (one copy, or none with
  `append_with`, which lends a zeroed slice to encode in place) and commits
  with one reservation, the fewest device writes kept in flight together, and
  one barrier: 100 records of 64 bytes are one write and one flush.
  `PageBatch` checks writes as they are added, refuses overlaps, and submits
  them together before one barrier. Both report exact positions.
- `store-io-engine`: a region with at least 1 MiB of data starts its data
  area on a 1 MiB boundary, so large transfers never straddle the units below
  the file system. On ext4 over a virtual disk, direct 1 MiB writes 48 KiB off
  a boundary measured 35% slower; the harness's sequential writes there went
  from 0.58x to 0.81x of raw. A reservation is charged only the extent: the
  gap comes from growing the file, or the region is placed unaligned when the
  disk is full, so a reservation's guarantee holds.
- `store-io-engine`: reads larger than one pooled buffer keep eight reads
  in flight (the scan pipeline) instead of one at a time; the harness had
  measured them at 33% of raw bandwidth with 8 MiB requests.
- `store-io-engine`: appends and page writes of any length; data larger
  than the largest pooled buffer is written in pieces kept in flight together,
  reusing at most eight buffers.
- `store-io-engine`: appends wait for the append ring to drain instead of
  failing with `TooManyInFlight` (`AppendFrontier::reserve_wait`, woken by
  completions, never by a timer).
- `store-io-engine`: a reservation guard poisons the device domain if an
  append's reserved range is abandoned unwritten, including by a panic.
- `store-io-engine`: raw ordered scans (`AppendRegion::scan`,
  `PageRegion::scan`, `ScanItem`, `ScanSummary`). Eight large direct reads in
  flight, delivered strictly in order to a visitor that decides where valid
  data ends. A scan never stops at bad data: a failing read is bisected to
  whole blocks on an idle queue, unreadable ranges are reported (adjacent ones
  merged) and skipped, and short reads report their missing bytes. Scans work
  on read-only and poisoned stores and change nothing.
- `store-io-engine`: recycle and release, run only when the caller asks.
  `recycle` waits for every operation in flight on the region, writes the
  next generation into the region header, makes it durable, and returns the
  new generation's handle; it does no other I/O. `release` marks the region
  released in the region table, then in its header, then deallocates its
  space, which later provisioning refills before reuse. The table goes first
  so an interrupted release never leaks space. Handles, tickets and positions
  of an old generation or a released region are refused
  (`StaleGeneration`, `NotReady`); `generation()` on region handles.
- `store-io` (facade): the simple API on the native backend, with no
  generics in user code. `Store::create`, `Store::open`, `Store::open_with`
  and `Store::open_readonly` take a path; the store derefs to the engine for
  regions, slots, batches, scans, recycle, release, reservations and the
  report. `AppendRegion`, `PageRegion`, `Slot`, `AppendBatch`, `PageBatch`
  and `Reservation` name the native types; `Directory::open` opens a
  directory-mode handle; `probe` reports the evidence and class of a
  directory's device. Every error and evidence type is re-exported.
  `NativePlatform` is the Windows backend on Windows and the Linux backend on
  Linux.
- `store-io-conformance` crate: the suite every platform backend must pass,
  on any file system. Fifteen scenarios: the platform contract (exclusive
  create and not-found mapping, sizes, many operations in flight completing
  once each with their buffers, durable writes and flushes, queue limits,
  read-only handles, rename, unlink and directory sync, the ownership lock,
  range state after a full write, release, the probe listing what it could
  not read) and store behaviour on the platform (round trip through a
  reopen, a read-only open that changes nothing, ownership, directory
  replace). It passes on the simulator, NTFS and ext4.
- CI: a dm-error job puts the file system on a device-mapper target that
  is switched mid-run to fail every I/O; no write may succeed after the
  first failure, and every acknowledged record must survive healing.
- CI: conformance and end-to-end tests on loop-mounted ext4 and XFS images
  with barriers on (`STORE_IO_TEST_DIR`).
- `store-io-posix`: `PosixPlatform` is `Clone` (clones share the retry
  counters).
- `store-io-engine`: compile-fail suite (rustdoc `compile_fail` tests, no
  third-party harness): an integer never type-checks as a position, a
  position or receipt cannot be built by hand, a ticket is not a position and
  a receipt is not a ticket, a ticket cannot be copied, and dropping a ticket
  unused is flagged. Each case has a compiling twin.
- CI: a Miri job checks the unsafe buffer code (arena, pool, lock-free
  queue, secure wipe) for undefined behaviour; the heavy concurrency tests
  run fewer iterations under Miri.
- CI: a loom job model-checks the buffer pool's free lists, the append
  frontier, the flush domain and the region gate.
- `harness/`: the performance harness (a standalone, unpublished workspace)
  and its first results on the development machine (Windows NTFS on a
  consumer NVMe; WSL2 ext4). Against the raw write-and-flush primitive and
  fsys 1.1.3: a lone durable 4 KiB append runs at 1.06x raw and 1.29x fsys
  (43x fsys's default configuration); 64 concurrent durable writers at 23x
  raw and 1.76x fsys; `AppendBatch` at 1.0-2.6x raw and 1.2-4x fsys;
  sequential 1 MiB writes at 1.06x raw and 3.5x fsys. Results name the
  device, class, file system, OS and store options.
- `docs/GUIDE.md`: a walk through store-io from the first durable write to
  recovery (receipts, regions, batches, many writers, slots and directory
  files, scans and `resume_at`, the device report, every error and what to
  do, reservations, recycle and release, tuning).
- `docs/FORMAT.md`: the on-disk format of a store, precise enough for an
  independent reader (byte layouts, CRC coverage, validation order, winner
  rules, fill pattern, crash consistency of every change).
- `docs/PLATFORMS.md`: what store-io does on Windows and Linux, the
  durability primitive behind each operation, and known limits.
- `docs/DURABILITY.md`: classes, evidence, every reason and missing item,
  trust and labels, the flush domain and join rule, `covers()`, fail-stop.
- `README.md`: status, quick start and the documentation index.
- `docs/API.md`: every public item, grouped by purpose (replaces the 0.1
  placeholder).
- `store-io`: re-exports `RegionKind`, `DomainStats`, `CertId`, `Reason`,
  `Missing` and their sets, and `DurableOpen`.
- `store-io` binary (feature `cli`): `store-io probe <dir>` and
  `store-io info <store>` (read-only).
- End-to-end tests of the simple API on the machine's real file system
  (NTFS, ext4); where a device is refused they use the labelled override and
  check that every receipt carries it.
- `store-io-engine`: directory mode. `Directory::replace` swaps a whole
  file atomically and durably (temporary file in the same directory, exact
  length, full flush, rename over the target, directory flush); after any
  crash the file holds exactly the old or the new bytes. A failure from the
  rename on, or a failed write or flush of the new bytes, is
  `DurabilityUnknown` and poisons the handle; an unsupported directory flush
  is never success. `read` (direct I/O), `remove` (durable) and `sync`. The
  device is probed with the first file and refused per the caller's `Trust`.
- `store-io-platform`: `Platform::set_len` (exact file size; `ftruncate` on
  Linux, end-of-file information on Windows).
- `store-io-core`: `errno::is_already_exists`, judged per numbering.
- `store-io-core`: `errno::is_not_found`, judged per numbering (errno,
  Win32, NTSTATUS); the engine no longer treats errno 3 as "not found".
- `store-io-sim`: `FaultPlan::fail_dir_sync` and `World::dir_syncs()`.
- `store-io-engine`: space reservations and accounting. `Store::reserve`
  checks the tag's hard cap (`Store::set_cap`) and grows the container so that
  regions provisioned from the `Reservation` can never run out of space; it
  is the only place a full file system or quota surfaces, as
  `NoSpace { tag }`, and nothing is poisoned. Provisioning without a
  reservation grows the container past every outstanding reservation, so it
  never takes space promised to another tag. `Store::space` reports the
  container, ready and released regions, reservations, and logical and
  physical usage per tag; `Store::extent_of` gives a region's footprint.
- `store-io-format`: region table entries record the caller's
  space-accounting tag (4 of the 16 reserved bytes), so per-tag usage is
  derived again on every open.
- `store-io-engine`: per-region admission gate. Every data operation holds a
  pass for its I/O; recycle and release retire the region and wait for the
  last pass, so no write of an old generation lands after its successor
  exists. Read-modify-write ordering, proven with loom.
- `store-io-engine`: `Debug` for `Store`, the region handles and batches.
- `store-io-core`: `errno::is_media_error` tells device read failures apart
  from bad requests (errno, Win32 and NTSTATUS codes).
- `store-io-sim`: `World::reads()`, `World::file_id()` and
  `FaultPlan::short_read`.
- `store-io-sim`: `World::writes()` for arming write faults; data transfers
  must meet direct-I/O alignment (offset and length in logical blocks, buffer
  4096-aligned) or complete with `EINVAL`, as on real devices.
- `store-io-core`: `NotWrittenCause::Overlap`.
- `store-io-core`: `NotWrittenCause::NotPositioned`.
- `store-io-core`: `OsError` implements `std::error::Error`, so raw
  platform results work with `?` in callers returning boxed errors.
- `store-io-sim`: `World::flushes()` for arming flush faults.
- `store-io-buf`: loom-aware spin hint in the free-list retry loops.
- Workspace-wide package metadata and the REPS lint set as `[workspace.lints]`.
- CI packages every crate in dependency order (`cargo package --workspace`).
- `dev/ROADMAP.md`: v0.2 and v0.3 exit criteria marked with what is verified and what remains.
- `dev/DIRECTIVES.md`: the simple-API rule (simple, batch and engine layers;
  `docs/GUIDE.md` tutorial) and the rule that a lone durable write, concurrent
  writers and caller batches are all fast and all gated.
- `dev/ROADMAP.md`: performance gates for the lone-writer, concurrent-writer
  and caller-batch patterns; the phase 1 API sketch is layered.
- `dev/TODO.md`: the later list (hardware, measurements, settings changes,
  in-house replacements for `thiserror` and `zeroize`, design gaps).

### Changed

- `store-io-engine`: receipts are exact. A ticket records the first device
  flush that can cover its write and a receipt the flush its barrier waited
  for; `DurableReceipt::covers` holds exactly when the write completed before
  that flush (or, for append regions, lies in the durable prefix). Tickets and
  receipts from different opens of a store never match.
- `store-io-core`: `Op`, `NotWrittenCause`, `CorruptionKind` and `Capability`
  are `#[non_exhaustive]`.
- `dev/ROADMAP.md`: research phase progress. Thirteen research tracks, a
  critic pass and the synthesis are complete; requirement amendments await
  approval; measurements on bare-metal Linux, a power-loss-protected NVMe and
  macOS are outstanding.
- Hardware-bound measurements move to `dev/TODO.md` (recorded in the roadmap
  per the anti-deferral rule); they gate the certified 1.0, not usable 0.x
  releases.
- `dev/ROADMAP.md`: research phase closed; build order changed so the first
  usable release (v0.3) covers Windows and the Linux synchronous tier, with
  io_uring, macOS, multi-device and passthrough after it and certification at
  1.0.
- `dev/ROADMAP.md`: Linux CI conformance runs on loop-mounted ext4 and XFS
  images with barriers on; the probe found that GitHub's Ubuntu runners mount
  their root filesystem `nobarrier`, which store-io classes as unsafe.

### Fixed

- `store-io-win`: data flushes went through overlapped handles. On such a
  handle `NtFlushBuffersFileEx` may return `STATUS_PENDING`, which was
  counted as success (a barrier could report durability before the flush
  finished), and the kernel would then write its status block into a stack
  frame that had already returned; `FlushFileBuffers` would wait forever on
  a queue handle that never signals. Every flush now goes through one
  synchronous handle per writable file, and a pending status is an error
  with its status block kept alive. It never triggered in 800 attempts on
  the development machine (found by the benchmark harness).
- `store-io-win`: `allocate` to a smaller size truncated the file, unlike the
  other backends; it now never shrinks, as the platform contract says (found
  by the conformance suite).
- `store-io-engine`: with keyed fill, the first chunk of every region (about
  1 MiB) was written as zeros instead of the pattern; the pattern now starts
  at the first byte of the data area.
- `store-io-engine`: provisioning counted only ready entries against the
  region table's capacity and sized the table encoding for the whole slot,
  so a table near full failed in the middle of provisioning and poisoned the
  store. Released entries now count, and a full table is refused with
  `NoSpace(Table)` before any I/O.
- `store-io-engine`: a metadata write that failed before reaching the
  device poisoned the store; only failures after submission poison now.
- `store-io-engine`: a region skipped at open (its header failed to verify)
  left its name free, and reusing the name made the table undecodable; names
  are now checked against every ready table entry.
- `store-io-engine`: a slot pair carrying a read-only-compatible feature
  this version does not know is refused (`Unsupported(FormatVersion)`)
  instead of overwritten.
- `store-io-engine`: release deallocated the region's header together with
  its data, undoing the Released record; only the data area is released now.
  On Windows release trims in place instead of making the container sparse,
  which had cost the store its power-safe class for good.
- `store-io-engine`: a crash during `create` left a container that would not
  open and blocked every later `create`; `create` now takes over a container
  that never finished (unlocked, no larger than the metadata area, no volume
  record) and refuses anything else.
- `store-io-engine`: a flush refused without an OS error was reported with
  an invented error code; it now carries none.
- `store-io-sim`: a read wholly past the end of a file panicked instead of
  transferring nothing.
- Doc comments that promised more than the code does (`UntrustedBus`,
  `UserPowerProtection`, the table's entry limit, fuzzing of the format
  crate).
- `store-io-engine`: concurrent durable writers no longer queue behind one
  another's flushes. A barrier's followers held an I/O queue for the whole
  flush wait, and a caller finding every queue busy blocked on one fixed
  queue; now only the flush leader borrows a queue, for the flush alone, and
  a caller waits for whichever queue is returned first (found by the
  benchmark harness with 64 writers).
- `store-io-engine`: an append or page write larger than the largest pooled
  buffer failed with `PoolExhausted`; a page read did not check the
  position's volume.
- Lints that only fire on some toolchains and platforms: the free-list
  sequence comparison is a `match` (clippy 1.85), Linux `madvise` calls
  carry their safety comments in dedicated helpers, and the simulator's
  crash path takes the cache with `mem::take`.

---

## [0.1.0] - 2026-10-08

The project scaffold. Reserves the crate name; no public API.

### Added

- Crate manifest (edition 2024, MSRV 1.85, `Apache-2.0 OR MIT`), with the
  facade crate as the workspace root so backend, simulator, conformance and
  harness crates can join as members.
- `src/lib.rs` with the REPS crate-root lint set and the crate overview.
- `README.md`, `CHANGELOG.md`, `REPS.md`, `LICENSE-APACHE`, `LICENSE-MIT`.
- `dev/DIRECTIVES.md` (engineering standards, definition of done, release
  ceremony) and `dev/ROADMAP.md` (research, architecture and build phases
  with exit gates and per-device-class performance gates).
- CI: format, clippy, test and doc on Linux, macOS and Windows, on stable and
  1.85; a package dry run; `cargo audit` and `cargo deny`.
- `rust-toolchain.toml`, `clippy.toml`, `rustfmt.toml`, `deny.toml`,
  `.gitattributes`, `.github/FUNDING.yml`.
- `docs/API.md` and `docs/release/v0.1.0.md`.

[Unreleased]: https://github.com/jamesgober/store-io/compare/v0.9.5...HEAD
[0.9.5]: https://github.com/jamesgober/store-io/compare/v0.9.4...v0.9.5
[0.9.4]: https://github.com/jamesgober/store-io/compare/v0.9.3...v0.9.4
[0.9.3]: https://github.com/jamesgober/store-io/compare/v0.9.2...v0.9.3
[0.9.2]: https://github.com/jamesgober/store-io/compare/v0.9.1...v0.9.2
[0.9.1]: https://github.com/jamesgober/store-io/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/jamesgober/store-io/compare/v0.8.1...v0.9.0
[0.8.1]: https://github.com/jamesgober/store-io/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/jamesgober/store-io/compare/v0.7.1...v0.8.0
[0.7.1]: https://github.com/jamesgober/store-io/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/jamesgober/store-io/compare/v0.6.8...v0.7.0
[0.6.8]: https://github.com/jamesgober/store-io/compare/v0.6.7...v0.6.8
[0.6.7]: https://github.com/jamesgober/store-io/compare/v0.6.6...v0.6.7
[0.6.6]: https://github.com/jamesgober/store-io/compare/v0.6.5...v0.6.6
[0.6.5]: https://github.com/jamesgober/store-io/compare/v0.6.4...v0.6.5
[0.6.4]: https://github.com/jamesgober/store-io/compare/v0.6.3...v0.6.4
[0.6.3]: https://github.com/jamesgober/store-io/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/jamesgober/store-io/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/jamesgober/store-io/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/jamesgober/store-io/compare/v0.5.1...v0.6.0
[0.5.1]: https://github.com/jamesgober/store-io/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/jamesgober/store-io/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/jamesgober/store-io/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/jamesgober/store-io/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/jamesgober/store-io/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/jamesgober/store-io/compare/v0.1.0...v0.3.0
[0.1.0]: https://github.com/jamesgober/store-io/releases/tag/v0.1.0
