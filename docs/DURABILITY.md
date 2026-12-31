# store-io &mdash; Durability

> What a store-io receipt means and how it is earned: the four durability classes and the evidence that decides them, every reason and every piece of missing evidence the report can show, trust inputs and receipt labels, how barriers share device flushes, what `covers()` checks, fail-stop poisoning, what a receipt does and does not prove, and how all of this is tested. Each section names the source it describes.

---

## Contents

1. [The promise](#1-the-promise)
2. [The four classes](#2-the-four-classes)
3. [How evidence decides the class](#3-how-evidence-decides-the-class)
4. [Reasons](#4-reasons)
5. [Missing evidence](#5-missing-evidence)
6. [Trust inputs and receipt labels](#6-trust-inputs-and-receipt-labels)
7. [How each class writes](#7-how-each-class-writes)
8. [The flush domain and the join rule](#8-the-flush-domain-and-the-join-rule)
9. [Tickets, receipts and `covers()`](#9-tickets-receipts-and-covers)
10. [Fail-stop poisoning](#10-fail-stop-poisoning)
11. [What a receipt proves, and what it does not](#11-what-a-receipt-proves-and-what-it-does-not)
12. [Untorn writes](#12-untorn-writes)
13. [How store-io is tested](#13-how-store-io-is-tested)

---

## 1. The promise

store-io makes one promise: a `DurableReceipt` exists only once the bytes it covers are durable on the device, under that device's fault model, at the class the receipt names. Everything below explains how a store decides that class, how it earns each receipt, and where the promise ends.

The class is decided once, when a store is created or opened, from **evidence**: facts the device, the operating system and the file system report about the path. Operating-system cache toggles, vendor tables and timings never promote a device.

Source: [`crates/store-io-engine/src/receipt.rs`](../crates/store-io-engine/src/receipt.rs), [`crates/store-io-core/src/decide.rs`](../crates/store-io-core/src/decide.rs)

---

## 2. The four classes

| Class | Report text | Meaning | Durable open |
|---|---|---|---|
| `PowerSafe` | `power-safe` | The device keeps its write cache through power loss: it reports no volatile write cache and its health shows the backup working, or store-io's own list holds a power-cut certificate for that exact drive (none yet, section 6) and its health shows the same. A completed durable write is durable; barriers need no flush. | Allowed |
| `FlushRequired` | `flush-required` | The device has a volatile cache and the operating system passes flushes to it. Data is durable once a flush issued after the write completed has itself completed. | Allowed |
| `Unverified` | `unverified` | The evidence could hide suppressed flushes. | Refused unless attested or overridden |
| `Unsafe` | `unsafe` | Something in the stack is known to drop or fake durability. | Refused unless overridden |

Every class except `PowerSafe` needs a device flush for a barrier, including a refused class that was overridden. A read-only open is never refused: reading is always allowed.

Source: [`crates/store-io-core/src/class.rs`](../crates/store-io-core/src/class.rs) (`DurabilityClass`), [`crates/store-io-engine/src/open.rs`](../crates/store-io-engine/src/open.rs) (`open_inner`)

---

## 3. How evidence decides the class

The decision is a pure function of the evidence and the caller's trust inputs (section 6), with no I/O, so the same report always gives the same class. The rules apply in this order:

1. **Unsafe**, if any unsafe reason applies (section 4): an unsafe file system (tmpfs, ramfs, FUSE, a network file system, overlayfs, FAT or exFAT, a pass-through file system such as 9p, drvfs or virtiofs, bcachefs), a RAM disk, direct I/O that is not honoured, data journaling, no write barriers, disabled syncs, compressed or software-encrypted files, flushes the OS reports unsupported or suppresses, Windows "turn off write-cache buffer flushing", parity RAID with a write hole, or a missing full-flush primitive on macOS. The unverified reasons that also apply are reported alongside.
2. **Unverified**, if any unverified reason applies: an unqualified file system, a weak error mode, write-through reported over a cache whose presence is unknown, a USB device, a write-behind mirror member, a filter driver, a loop device, a remote target, a storage pool, a hypervisor, or mount options or file flags that could not be read; on macOS, a device not known to be internal, or a full-flush primitive not checked. An attestation lifts this to `FlushRequired`.
3. Otherwise nothing known makes the stack unsafe, and three facts can still block power-safe: a layer that may allocate on overwrite (thin provisioning, deduplication, a virtual-disk file, a copy-on-write file system, a sparse file, or a container whose blocks a writable open found shared with another file or could not read whole: a reflink copy, D-198), a write-back cache layer, and, on Linux, a stack that could not be followed whole (`Stack` is listed as missing). The first two add their reason to the report; macOS also blocks power-safe.
   Where possibly shared blocks are the *only* thing in the way, a device that would have been power-safe (by its evidence in step 5 or a certificate in step 4) is **FlushRequired** at once, keeping the label it would have had: its writes are durable, and the flush is for the new block a write into a shared one allocates.
4. **PowerSafe (certified)**, if store-io's own list holds a power-safe certificate for the probed drive (section 6), nothing blocks power-safe, and the drive's health shows its backup working. No drive is on the list yet.
5. If the device reports **no volatile write cache** and nothing blocks power-safe:
   - health readable and the backup working: **PowerSafe**;
   - health reports a failed backup: **Unverified** (reason `BackupFailed`; where the OS is known to pass no flush, `Unsafe` by step 1). A flush does not help here: the NVMe specification lets a drive without a volatile cache do nothing on one. The same holds where the drive does not say whether it has such a cache;
   - health unreadable: **FlushRequired**, flagged in the report as a *power-safe candidate*.
6. **FlushRequired**, if the operating system is known to pass flushes to the device: on Windows, the class driver reports flush support; on Linux, the block queue's cache mode is `write back`; on macOS, the full-flush primitive is supported (on an internal device: step 2).
7. Otherwise **Unverified**, with reason `CacheStateUnknown` (an attestation lifts it as in step 2).

A store over several disks is decided on its weakest member ([Platforms](./PLATFORMS.md): Linux; Windows since 0.9.2).

Missing evidence never raises the class: a fact that cannot be read stays unknown, and every rule needs a known fact to promote. A device that reports a volatile cache, under an OS that passes flushes, on a file system whose options and flags were read, is therefore `FlushRequired` however much else is missing, and a device whose cache state cannot be read at all is `Unverified`.

Source: [`crates/store-io-core/src/decide.rs`](../crates/store-io-core/src/decide.rs) (`decide`, `unsafe_reasons`, `unverified_reasons`, `flushes_reach_device`), [`crates/store-io-core/src/evidence.rs`](../crates/store-io-core/src/evidence.rs)

---

## 4. Reasons

A reason says why a device is below power-safe, why it was refused, or (`CertificateDiffers`) why no certificate counts for it. The report and the `UnsafeDevice` and `Unverified` errors print the text in the second column.

| Reason | Text | Effect | Raised when |
|---|---|---|---|
| `FsUnsafe` | filesystem cannot provide durable direct I/O (tmpfs, FUSE, network, 9p, FAT, RAM disk) | Unsafe | The file system is tmpfs/ramfs, FUSE, network, overlay, a Windows cloud placeholder, FAT/exFAT, pass-through or bcachefs; or the device is a RAM disk; or direct I/O is known not to be honoured. |
| `FsUnqualified` | filesystem not yet qualified for durable writes | Unverified | ReFS, HFS+, btrfs, ZFS, F2FS, Linux ntfs3, or an unrecognised file system. Qualified today: NTFS, ext4 (including ext3 mounts), XFS, APFS, a raw block device. |
| `DataJournal` | mounted with data journaling | Unsafe | ext4 `data=journal`, or the file's `+j` attribute. |
| `NoBarrier` | mounted without write barriers | Unsafe | `nobarrier`, `barrier=0`/`none`/`off`, F2FS `fsync_mode=nobarrier`. |
| `SyncDisabled` | filesystem syncs disabled (for example ZFS sync=disabled) | Unsafe | `sync=disabled`, or an overlay mounted `volatile`. |
| `InodeFlags` | file has data journaling, compression or software encryption enabled | Unsafe | The file is compressed or encrypted (inode flags, `statx` attributes, mount-level compression on Linux; compressed or EFS-encrypted attributes on Windows). |
| `WeakErrorMode` | errors=continue or no journal: metadata errors may be ignored | Unverified | `errors=continue`, `journal_async_commit`, `noload`, `norecovery`, an ext4 without a journal, or an external journal (`journal_dev=`, `journal_path=`). |
| `FlushSuppressed` | operating system reports write-through over a device with a volatile cache | Unsafe | The OS cache mode is write-through while the device reports a volatile cache that is not known to be disabled. |
| `FlushUnsupported` | operating system reports that cache flushes are not supported | Unsafe | Windows only: the class driver reports no flush support. |
| `UserPowerProtection` | "turn off write-cache buffer flushing" is set: flushes never reach the device | Unsafe | Windows only: the user-defined power protection setting is on. An attestation does not lift it; only an override does. |
| `ParityWriteHole` | parity RAID without a write journal or partial parity log | Unsafe | An MD RAID 4/5/6 array whose consistency policy is neither `journal` nor `ppl`, or cannot be read. |
| `WriteBehind` | mirror member acknowledges before writing (write-behind) | Unverified | An MD array whose write-intent bitmap has a non-zero write-behind backlog. |
| `CacheLayer` | a write-back cache layer sits in the stack | Blocks power-safe | An LVM cache or writecache volume, bcache in write-back mode, or dm-integrity (its journal is held in memory until a flush). |
| `AllocatingLayer` | a thin, copy-on-write or virtual-disk layer may allocate on overwrite | Blocks power-safe; Unverified for a loop device | An LVM thin pool or snapshot, VDO deduplication, a copy-on-write file system, a sparse file (Windows), or a container that shares blocks with a reflink copy or whose extent map cannot be read whole (`StoreReport::shared`; for sharing found, `Store::unshare` ends it at the next open); a loop device makes it Unverified. A virtual-disk-file layer is reported for a macOS disk image. |
| `Hypervisor` | running under a hypervisor, which may drop or delay flushes | Unverified | A hypervisor is detected, or the disk is a virtual device. |
| `FilterDriver` | a filter driver or software encryption layer sits in the stack | Unverified | A filter layer in the stack. Defined, but no backend detects one yet. |
| `UntrustedBus` | device bus (USB) commonly drops or reorders flushes | Unverified | The device is attached over USB. (An unknown bus does not raise it.) |
| `RemoteTarget` | device kept by another system: over a network or fabric (NVMe over fabrics, iSCSI, Fibre Channel, NBD, RBD) or a user-space server | Unverified | What it acknowledges is the remote target's to keep, and no evidence of that target's storage reaches the probe. Linux: an NVMe namespace with a controller whose `transport` is not `pcie` (or Apple silicon's `apple-nvme`), every controller of a multipath subsystem counted; a SCSI disk under an iSCSI session or a Fibre Channel remote port, or on an SRP, iSCSI or Fibre Channel host driver; NBD, Ceph RBD, RNBD, DRBD, ATA-over-Ethernet, ublk, s390 DASD, PowerFlex and Portworx devices. Windows: the iSCSI and Fibre Channel bus types. An NVMe transport that cannot be read leaves the bus unknown instead, and the namespace's Identify and SMART data unused (so not power-safe from them). |
| `StoragePool` | a storage pool (Windows Storage Spaces) with its own resiliency and caching sits under the volume | Unverified | Windows: the disk's bus type is Storage Spaces. (It is not a hypervisor's disk, and the pool's own disks are not probed.) |
| `MountUnread` | mount options or file flags could not be read (one of them may make writes unsafe) | Unverified | The mount options or the file's flags could not be read, on any file system (`MountOptions` or `InodeFlags` is then listed as missing): an option such as `nobarrier`, or a flag such as data journaling (`+j`), compression or encryption, would have gone unseen. On Windows only the file's attributes are read. |
| `BackupFailed` | SMART reports the volatile-memory backup has failed | Unverified; Unsafe where the OS is known to pass no flush | NVMe SMART critical warning bit 4 is set on a device that does not report a volatile cache. |
| `CacheStateUnknown` | volatile write cache state could not be read | Unverified | Write-through reported over a cache of unknown presence, or no rule could show that flushes reach the device. |
| `FullFlushUnsupported` | the full-flush primitive (macOS F_FULLFSYNC) is not supported, or was not checked | Unsafe if known unsupported, Unverified if unknown | macOS only: `F_FULLFSYNC` refused on the store's file or directory; unknown on a read-only open, which makes no flush check. |
| `KnownBug` | known kernel or driver bug affecting this configuration | &mdash; | Deprecated: no rule raises it. Gone in 1.0. |
| `CertificateDiffers` | this drive model has a power-cut certificate, but none covers this firmware, capacity, block format, file system and stack, or one of them could not be read | None: the class is the one the evidence gives | A drive of a listed model that no entry covers whole: newer firmware, for example, or a file system or encryption layer the test did not have (section 6). Not listed where the store is `Unsafe` or `Unverified` for other reasons, and never while the list is empty. |
| `DeviceNotInternal` | device not known to be internal (an external drive, a disk image, or not identified) | Unverified | macOS only: the device, read through DiskArbitration, is not known to be built in. Internal means all of: DiskArbitration calls it internal; its protocol is `Apple Fabric` (on Apple silicon, decided by the machine, not the build: only that), or on an Intel Mac also `PCI-Express` or `SATA`; its media is known to be neither removable nor ejectable; the mount is not removable; it is neither a disk image nor a virtual machine's disk; IOKit shows its media on a single line of parents (no RAID set or multi-store container) hanging from no Thunderbolt-tunnelled PCIe link (`IOPCITunnelled`); and its registry path names no Thunderbolt or USB controller. Anything else is not known to be internal: an SD card, an external enclosure, a Mac Pro's PCIe card on Apple silicon, a device DiskArbitration does not describe or IOKit cannot read. |
| `SyncedFolder` | a cloud program syncs this folder and may remove, replace or copy the file while it is in use: keep the store elsewhere (copy_store takes it to another folder) | None: the class is what the drive gives. No new store is made there, and the report warns of one that is there (`Trust::synced_folders`) | Windows only: the store's folder, or one above it, is registered with Windows as a sync root (OneDrive registers its own). A program that does not register is not found. |

Source: [`crates/store-io-core/src/class.rs`](../crates/store-io-core/src/class.rs) (`Reason`), [`crates/store-io-core/src/decide.rs`](../crates/store-io-core/src/decide.rs), [`crates/store-io-posix/src/probe/`](../crates/store-io-posix/src/probe/), [`crates/store-io-posix/src/mac/probe.rs`](../crates/store-io-posix/src/mac/probe.rs), [`crates/store-io-win/src/probe/`](../crates/store-io-win/src/probe/)

---

## 5. Missing evidence

Evidence a backend could not obtain is listed in the report and in the `Unverified` error. Two items decide by themselves: without `MountOptions` or `InodeFlags` the store is `Unverified` (`MountUnread`), because `nobarrier`, data journaling, compression or encryption would have gone unseen; and on Linux, without `Stack` it is never `PowerSafe`. Any other only means that a rule that needed the fact could not promote the device.

| Missing | Text | Typically missing when |
|---|---|---|
| `Identify` | device identify data (needs a readable device node) | The device node cannot be opened (Linux without permission), the device is not NVMe, or no physical disk is found behind the volume. |
| `Smart` | SMART / health log (needs privilege on Linux) | As above; health is read only from the NVMe health log. |
| `CachePresence` | volatile write cache presence | Identify is missing and nothing else reports the cache type. |
| `CacheEnabled` | volatile write cache enabled state | The cache feature or property cannot be read. |
| `OsCacheMode` | operating-system cache mode | Linux: no readable `queue/write_cache`; Windows: no write-cache property. |
| `AtomicFields` | device atomic-write fields | The NVMe namespace data cannot be read. |
| `DioAlignment` | direct-I/O alignment | Linux: `statx` does not report it (before 6.1, or not supported by the file system); Windows: no storage information. |
| `Stack` | storage stack layers below the filesystem | Always on Windows (the stack below the volume is not walked); on Linux when the sysfs walk met a layer it does not know or a disk it could not reach, or there is no block device to walk from (btrfs, overlay, network, FUSE). |
| `MountOptions` | filesystem mount options | Linux: ext4's effective options (`/proc/fs/ext4/<dev>/options`), or for another file system the mount in `/proc/self/mountinfo`, cannot be read: a process whose `/proc` is hidden or cut down (systemd's `ProcSubset=pid`, a bare chroot). |
| `InodeFlags` | file attribute flags | The file system has no inode flags, or they cannot be read. |
| `PageCache` | page-cache residency of a range (Linux `cachestat`) | Always on Windows; on Linux when `cachestat` is unavailable (before 6.5). |

On macOS every item but `MountOptions` and `InodeFlags` is always listed: the system offers no unprivileged way to read them, and its classes rest on the full flush instead ([Platforms](./PLATFORMS.md)).

Source: [`crates/store-io-core/src/class.rs`](../crates/store-io-core/src/class.rs) (`Missing`), [`crates/store-io-posix/src/probe/mod.rs`](../crates/store-io-posix/src/probe/mod.rs), [`crates/store-io-win/src/probe/mod.rs`](../crates/store-io-win/src/probe/mod.rs)

---

## 6. Trust inputs and receipt labels

`StoreOptions::trust` carries two explicit inputs. Each one changes the label on every receipt the store issues where it takes effect, so the choice is never hidden.

| Input | Effect | Label |
|---|---|---|
| none | The class from evidence alone. | `Evidence` |
| `attestation: Some(id)` | Lifts `Unverified` to `FlushRequired`. Has no effect on any other class. | `Attested(id)` when it lifted |
| `override_refusal: true` | Allows a durable open on an `Unverified` or `Unsafe` device. The class stays `Unverified` or `Unsafe`, and every barrier issues a device flush. | `Overridden(reasons)` |

The number in an attestation (`CertId`) is the operator's own: store-io records it and prints it, and checks nothing about it.

**`Certified(id)` is store-io's own statement, and no caller can set it.** store-io carries the list of drives that passed its power-cut test and matches the probed drive against it: the same model, firmware, capacity (the namespace's) and logical block size, on an NVMe bus, one drive with nothing between it and the file system but partitions or plain linear mappings (an ordinary LVM volume), on a system and file system the test ran on. Windows does not tell store-io which layers lie under a volume (BitLocker, a caching filter), so no certificate counts there until the probe can see them. **The list is empty: no drive has been tested yet, so no receipt says `Certified`** (section 13, "Planned"). There are two kinds of certificate:

- **Power-safe**: writes survived the cuts with no flush sent. It makes the drive `PowerSafe` (rule 4 in section 3) while its health log can be read and shows the backup working. With the health unreadable the class stays what the evidence gives, flagged as a power-safe candidate.
- **Flush-required**: flushed writes survived, so the drive's flushes are honest. It promotes nothing: where the class is `FlushRequired` because the drive has a volatile cache, only the label changes.

A drive of a listed model that no entry covers, one with newer firmware for example, keeps the class and the label its evidence gives, and the report says why (`CertificateDiffers`). A certificate never lifts an unsafe or unverified stack, and there is none for a virtual machine's disk, a USB drive or a Mac.

Up to 0.8, `Trust::certificate` took any number from the caller. On a stack with nothing else against it, the class became `PowerSafe`, the label `Certified`, and flushes were left out, with nothing to show that the drive could do without them. It is gone. A caller who vouches for a stack uses `attestation`, which never leaves a flush out.

An `Overridden` receipt proves only that store-io issued the most conservative primitive it had: a plain write, and a device flush at every barrier. Use an override for development on virtual machines, CI runners and laptops, never for data you cannot lose.

The report prints the class, the label, whether the open was allowed or overridden, the power-safe-candidate note, every reason and every missing item.

Source: [`crates/store-io-core/src/decide.rs`](../crates/store-io-core/src/decide.rs) (`Trust`, `DurableOpen`, `refused`), [`crates/store-io-core/src/class.rs`](../crates/store-io-core/src/class.rs) (`ReceiptLabel`, `CertId`), [`crates/store-io-engine/src/store.rs`](../crates/store-io-engine/src/store.rs) (`StoreReport`)

---

## 7. How each class writes

The class fixes a store's write policy for the life of the open:

| Class | Data and metadata writes | Barrier (`sync_through`, batch commit, slot commit) |
|---|---|---|
| `PowerSafe` | Durable at completion: `RWF_DSYNC` on Linux files; on Windows and Linux block devices, the write followed by a data flush before completion is reported. (Provisioning writes a new region's fill plainly, then one full flush.) | No device flush: returns at once (or `Poisoned`). A region that forces data sync (`RegionOptions`) flushes all the same. |
| `FlushRequired` | Plain direct writes | One device data flush, shared through the flush domain (section 8) |
| `Unverified`, `Unsafe` (overridden) | Plain direct writes | One device data flush, shared through the flush domain |

Some steps use a **full flush** (data and metadata of the whole file) instead, outside the flush domain: creating a store, the start of every writable open, provisioning or growing a region, unsharing, copying or restoring a store, and writing a directory-mode or exported file. A failed full flush of an open store poisons it.

The [Platforms](./PLATFORMS.md) document lists the exact system calls behind each primitive.

Source: [`crates/store-io-engine/src/store.rs`](../crates/store-io-engine/src/store.rs) (`policy_of`, `durable_slot`), [`provision.rs`](../crates/store-io-engine/src/provision.rs) (`flush_all_accounted`), [`crates/store-io-engine/src/io.rs`](../crates/store-io-engine/src/io.rs) (`barrier`)

---

## 8. The flush domain and the join rule

Each open store has one **flush domain**, shared by every region of that store. It decides when a barrier needs a new device flush and lets concurrent barriers share one, with no timer, no window and no waiting for company.

The domain keeps two counters: `issued`, the number of flushes started, and `done`, the highest `k` such that flushes `1..=k` all succeeded. By default at most one flush runs at a time (`StoreOptions::flushes_in_flight` allows up to four, on platforms that report a flush failure to each handle; elsewhere one runs at a time whatever it says; `done` still advances only over an unbroken run of successes, so a barrier is never satisfied past a flush that is unfinished or failed).

**The join rule.** A barrier must cover a set of writes that have all completed. After the last of them completed, it reads `e = issued` and needs `done >= e + 1`. Flush `e + 1` is started only after `issued` becomes `e + 1`, which happened after that read, so it was started after every covered write had completed. A device flush makes durable every write that completed before the flush was submitted, so flush `e + 1`, or any later one, covers the barrier's writes.

**Leader-inline flushing.** A barrier whose need is not met, and that finds no flush running, becomes the leader: it increments `issued` before issuing the flush, runs the flush on its own thread, publishes `done`, and wakes the others. A barrier that arrives while a flush runs waits for it; if that flush started too early to cover it, it loops and may lead the next one. A lone writer therefore pays exactly one flush, and concurrent writers share flushes.

**How a barrier waits.** It first gives its processor up, up to 32 times, reading `done`, and sleeps only if that was not enough; waits that keep running out stop yielding, so a device whose flushes outlast the yields sees one try in a few hundred. This changes only how a barrier waits, never when it is satisfied: a barrier still returns only on `done >= need`, and `done` still advances, under the lock, over an unbroken run of successes.

`Store::domain_stats()` reports `flushes` (flushes issued), `led` (barriers that issued their flush) and `joined` (barriers satisfied by a flush another barrier issued, or already satisfied). `already_durable` counts the receipts an append region's `sync_through` returned without any barrier because an earlier barrier already covered the ticket; such a receipt reports the real durable frontier, never just the ticket's end. Metadata writes on a flush-required store (region headers, slot commits, region-table updates) use the same domain and are counted too.

**No flush through another file.** A store's barriers flush its own container; no receipt depends on a flush made through another file or another store (directory mode flushes each file it writes, and a `StoreSet` flushes each store itself). So store-io never relies on a file system carrying one file's unsynced writes with another file's flush, which some stacks do and others do not. What the CI kernel's ext4 and XFS do with another file's buffered writes is recorded, not relied on ([Platforms](./PLATFORMS.md#flush-sharing-per-stack)).

**Append regions** also keep a durable prefix. A barrier first waits until every append up to its ticket has completed, takes the contiguous completed prefix, then runs the domain barrier, and only after the flush succeeds publishes that prefix as durable. `durable_through()` never passes a write that has not completed, and an append whose reserved range is abandoned unwritten (an error or a panic between reserving and writing) poisons the domain, so no later append can be acknowledged past the hole.

Source: [`crates/store-io-engine/src/domain/mod.rs`](../crates/store-io-engine/src/domain/mod.rs), [`crates/store-io-engine/src/frontier.rs`](../crates/store-io-engine/src/frontier.rs), [`crates/store-io-engine/src/region.rs`](../crates/store-io-engine/src/region.rs) (`sync_through`), [`crates/store-io-engine/src/io.rs`](../crates/store-io-engine/src/io.rs) (`Reserved`)

---

## 9. Tickets, receipts and `covers()`

Positions (`RegionPos`), write tickets (`WriteTicket`) and receipts (`DurableReceipt`) have no public constructors. A ticket exists only for a write that has completed; a receipt exists only after a durable write or a successful barrier.

Each carries the volume, the region, the region generation, and the **epoch**: a number unique to one open store in this process, taken from a process-wide counter when the store is opened.

| Value | Records |
|---|---|
| `WriteTicket` | Its byte range, and its flush number: `issued + 1` read when the write's completion was observed, the first flush that can cover it. |
| `DurableReceipt` | Its class and label; `durable_through()` and `is_prefix()`; `untorn()`; `data_synced()` (a data sync issued after the covered writes completed succeeded); and the flush number it waited for. That number is `u64::MAX` on a power-safe store (every completed write is durable) unless the region forces data sync, and `0` for an append that was already inside the durable prefix (no barrier ran) and for a slot commit. |

`receipt.covers(&ticket)` is true exactly when **all** of these hold:

1. the receipt and the ticket come from the same open store (same epoch);
2. the same volume, the same region and the same region generation;
3. and either
   - the ticket's flush number is not later than the receipt's: the receipt's flush was started after the ticket's write completed; or
   - the receipt says `is_prefix()` and the ticket's write ends at or before the receipt's `durable_through()`. An append region's `sync_through` gives such a receipt; `Submitter::barrier` and some durable submitter appends do not, because an earlier append may still be in flight.

Consequences worth knowing:

- A page-region receipt covers every ticket of that region and generation whose write completed before the receipt's flush started, not only the ticket passed to `sync_through`.
- On a power-safe store a receipt covers every ticket of its region, generation and open, because each such write was durable when it completed. While the drive's health is not known (below) that no longer holds: a write that completes then is covered by a receipt whose flush came after it, or by one given once a good answer is there again. A receipt older than its ticket covers it only if a good answer came between the write and the ticket, so that the drive kept the write by then. (A receipt for an append already inside the durable prefix covers only that prefix.) The receipts of a region forcing data sync carry a real flush number and cover only writes completed before that flush (so `covers` and `data_synced` together mean the write was flushed).
- A slot-commit receipt covers no ticket: slots have no tickets, and the receipt stands for the commit alone.
- A reopened store never vouches for an earlier open's writes: tickets and receipts from different opens never match, and `sync_through` refuses a foreign ticket (`ForeignPosition`). A ticket of an older generation is refused with `StaleGeneration`.
- `durable_through()` is, when `is_prefix()`, the offset before which every byte of the region is durable; otherwise the end of the covered write, and earlier bytes may not be durable.

Source: [`crates/store-io-engine/src/receipt.rs`](../crates/store-io-engine/src/receipt.rs), [`crates/store-io-engine/src/io.rs`](../crates/store-io-engine/src/io.rs) (`ticket`, `receipt`, `barrier`), [`crates/store-io-engine/src/region.rs`](../crates/store-io-engine/src/region.rs), [`crates/store-io-engine/src/open.rs`](../crates/store-io-engine/src/open.rs) (`EPOCH`)

---

## 10. Fail-stop poisoning

On Linux, a failed `fsync` or `fdatasync` can drop the dirty data it failed to write and clear the error, so that the next flush "succeeds" with nothing left to write. Retrying a flush can therefore report success for data that is gone. store-io never retries a flush and never reports success after one failed: the first failure poisons the store's flush domain, permanently.

The domain is poisoned by:

| Cause | Error the failing call returns |
|---|---|
| A device flush that fails (the leader gets the failure) | `DurabilityUnknown` |
| A data or metadata write that fails, or transfers fewer bytes than asked, after it was submitted | `DurabilityUnknown` |
| An append's reserved range abandoned unwritten (an error, or a panic while the reservation is held) | `DurabilityUnknown`, or the original error |
| A provisioning fill write that fails, or transfers fewer bytes than asked, after it was submitted (running out of space is `NoSpace` instead and poisons nothing) | `DurabilityUnknown` |
| A full flush of an open store that fails (provisioning, growth, unshare, a restore) | `DurabilityUnknown` |
| A metadata write (region header, region table, slot) that fails after it was submitted, or whose flush fails | `DurabilityUnknown` |
| `Store::poison()`, for a caller's watchdog that decided the device is hung | &mdash; |

After that:

- every write, barrier, provisioning, reservation, recycle, release and slot commit fails with `Poisoned { first }`, carrying the first cause;
- barriers waiting for a flush are woken and fail with `Poisoned`: the bytes they were to cover are written, and may or may not be durable. A slot commit, recycle, release, growth or provisioning waiting for the flush of a header or table it wrote fails with `DurabilityUnknown` instead;
- a barrier already satisfied before it saw the poison keeps its result, so receipts issued for flushes that completed before the failure stay valid;
- reads and scans keep working.

A poisoned store never recovers. Drop it, reopen, and recover with a scan: the writable open first flushes everything the device still holds, and whatever the scan then finds is durable. A `Directory` handle has its own poison with the same rules.

Failures *before* submission are different: `NotWritten` means no target changed, so a retry once its cause is fixed is safe (a `Directory` change may have written and removed its own temporary files), and `NoSpace` means that creating a store, a reservation, provisioning, growth, `unshare`, copy, swap, export, import, `probe` or `Directory` change found no room. Neither poisons the data paths. A write the operating system refused to accept at all is `Io` with `Op::Write`: nothing was submitted, and nothing is poisoned.

Source: [`crates/store-io-engine/src/domain/mod.rs`](../crates/store-io-engine/src/domain/mod.rs), [`crates/store-io-engine/src/io.rs`](../crates/store-io-engine/src/io.rs) (`unknown`, `Reserved`), [`crates/store-io-engine/src/store.rs`](../crates/store-io-engine/src/store.rs) (`poison`, `durable_slot`), [`provision.rs`](../crates/store-io-engine/src/provision.rs), [`crates/store-io-engine/src/directory.rs`](../crates/store-io-engine/src/directory.rs)

---

## 11. What a receipt proves, and what it does not

A receipt **proves**:

- every byte it covers was made durable by the primitive its class requires: a completed durable write on a power-safe store, or a device flush started after the write completed and finished without error;
- at the class it names, for the reason its label gives;
- for the writes `covers()` accepts (section 9), and, when `is_prefix()`, every byte of the region before `durable_through()`.

A receipt **does not** prove:

- **More than the class.** `FlushRequired` relies on the device honouring flushes; `PowerSafe` relies on the device's power-loss protection as reported by its own evidence, or as shown by a power-cut certificate on store-io's list (none yet). An `Overridden` receipt proves only that the most conservative primitive was issued.
- **That the bytes are correct.** In append regions, page regions and the files of a `Directory`, store-io does not frame or checksum caller data: an old or foreign page there is returned as it is (slots and shadow regions are checked, each in its way: [the guide, section 3](./GUIDE.md#3-append-regions-and-page-regions)). Your records need their own length and checksum, and the region generation if you recycle.
- **That NTFS finds it after every power cut, on a drive with a volatile write cache.** In rebuilt states where such a cache kept a later write and lost an earlier one, acknowledged bytes, whole files, a `replace` and a `swap_into` were undone, though every flush had returned ([platforms](./PLATFORMS.md#3-windows), limitations: what was seen and what to do). The same goes for every `Ok`, `Directory`'s and `swap_into`'s included.
- **That a drive's power-loss backup works at this moment.** A `PowerSafe` receipt says that the drive's health log, asked at most a minute before, showed the backup (the capacitors) working. What a store does when that changes, and what it cannot do, is below, under "While a `PowerSafe` store is open". Before 0.9.3 the health was read only when the store was opened, and receipts went on saying `PowerSafe` after a failure.
- **That the bytes stay readable.** Later media errors are reported by reads and scans (`Corruption(MediaError)`, `ScanItem::Unreadable`), never hidden.
- **Anything about writes it does not cover.** A write that completed but was not yet covered by a receipt may be lost, or, if it overwrote a page in place, found torn after a crash. Writes of other regions, other generations and other opens are outside its scope, even when the same flush happened to make them durable.
- **That the write was untorn.** `untorn()` is `false` on every receipt today (section 12).
- **That the region still exists.** After a recycle or a release, an old receipt still describes what was made durable then, but the region's later state is the caller's to track.

Source: [`crates/store-io-engine/src/receipt.rs`](../crates/store-io-engine/src/receipt.rs), [`crates/store-io-core/src/class.rs`](../crates/store-io-core/src/class.rs), [`crates/store-io-engine/src/io.rs`](../crates/store-io-engine/src/io.rs) (`receipt`)

### While a `PowerSafe` store is open

A store classed `PowerSafe` leaves out flushes because the drive says that it keeps its cache through a power cut. Its health log says whether that still holds, so the store asks for it again while it is open. The same goes for a `Directory`. No other class rests on the drive's health, and nothing is asked for it.

- **When.** A durable write, a barrier or a commit that finds the last answer ten seconds old has the drive asked again, on a thread of its own, and does not wait for it. A store that writes nothing asks nothing, nor does making, growing, recycling or releasing a region: those are flushed when the last good answer is a minute old. An open's own writes rest on the health the open has just read. What a copy, an import or an export into a store has written is flushed whatever the drive says; the drive is asked when all of it is down, before the new store is closed, and its answer is waited for. `Store::health()` asks at once and waits.
- **Several drives.** Each drive under a volume is asked for itself, on a thread of its own, so one that never answers hides nothing another says. At most one request per drive is out at a time in the whole process, however long the drive takes; the stores and directories on one drive share it, and its answer counts for each of them. Where the system cannot tell a drive from the next one in its place (Linux before 5.15, a disk on Windows that reports no serial number), each open store or `Directory` asks for itself. Closing waits for no answer. The store is `PowerSafe` while the last good answer of every drive is less than a minute old. A failure that ends the writing holds as soon as one drive reports it; after one that the store goes on with (that drive reports a cache, or your `Trust` allows it), the other drives are still asked.
- **The backup works:** nothing changes.
- **No good answer for a minute** (the drive cannot be asked, it fails, or it does not answer): writes are flushed and receipts say `FlushRequired`, until an answer is good again. The first durable write after a pause of a minute or more, in which no answer of any kind came either, waits for the answer, usually about a millisecond; if the drive does not give one, as long as the system takes to give it up. It waits before it takes hold of anything, so other writes meanwhile do not wait, nor reads, nor other changes to the same slot, shadow region or `Directory`, nor those that follow while the drive goes on saying nothing, nor a `Submitter`'s calls: they flush. (Only a commit or a change whose own writing took a minute or more waits again at its end, and then holds up what uses the same slot, shadow region or `Directory`.) The machine's sleep counts.
- **The backup has failed:** the store takes no more writes. The first call that meets it, and every later write and barrier, fails with an error that names the reason `BackupFailed`: `Poisoned`, or `DurabilityUnknown` (its `ctx.reason()`) where a commit or a header was already written; reads go on. A store opened with an attestation or with refused drives allowed goes on writing, with flushes and with receipts that say so.

What this does not give:

- **The time between two answers.** If the backup fails just after a good answer, receipts may say `PowerSafe` for up to a minute more, and a power cut then may lose what they cover. `HealthReport::durable` says how far each append region was durable when the last good answer was asked for: after a failure, copy what was acknowledged past that to another drive first.
- **A flush that means something.** For a drive that reports no volatile cache the NVMe standard gives a flush "no effect" (base specification 2.0d, section 7.1), and Linux sends it none. So `FlushRequired` on such a drive, while its health cannot be read, says that the flushes were asked for, and no more than that if its backup has failed meanwhile. This is why a failed backup stops a store and does not merely turn flushes on.
- **A right you gave up.** Linux checks the right to read the health log (`CAP_SYS_ADMIN`) at every request, not when the drive's device node is opened. A process that opens its store as root and then drops that right has a `FlushRequired` store a minute later, and `Store::health()` says why.
- **The end of the program behind a silent drive.** Closing a store waits for no answer. A program that ends while a drive owes one is another matter: the thread that asked is inside the system then, and Linux may keep the process until the system gives the request up. This has not been tested, on Linux or elsewhere.
- **A drive added later.** The drives are those found when the store was opened. One that joins an array or a volume while the store is open is asked only after the next open.
- **Nonsense in a health log.** store-io believes what the log says: one of all ones counts as a failed backup, one of all zeros as a good one. A log that is too short counts as no answer.
- **Proof on a failed drive.** This follows the standard and is tested on the simulator; it has not been seen on a drive whose backup failed.

Source: [`crates/store-io-engine/src/health.rs`](../crates/store-io-engine/src/health.rs)

### Shadow regions

A shadow region's commit ([Format](./FORMAT.md), section 22) gives more than a page region's write, because it never overwrites a page any durable version reaches:

| Event | What the next open serves |
|---|---|
| `commit` returned its `ShadowCommit` | That version, whole: its receipt means every page and the root are durable at the store's class. If its header slot later decays, the previous version is served and a rollback reported, never silently: `Lost` or `PossiblyLost` naming the lost version, or a lower bound of it when the slot's root does not decode; the cause most often `Decayed` (a commit acknowledged and then decayed before an unclean stop reads `UncleanStop`). |
| Later damage to a tree page of the newest root, found at open | The previous version, whole, with a rollback reported, as for a damaged root. |
| Later damage to a data page | The newest version; the damaged page's own reads fail with `Corruption` (an open reads the tree, not the data). |
| Damage to the slot that does not hold the version in use (say, after an accept) | The version in use, whole: a rollback is reported with `NoneLost`. |
| Neither root usable | Nothing: the region is listed as unavailable with its reason, never served in part. |
| A crash before the new root's write reached the device | The previous version, whole, with nothing to report: the new pages were written to free pages no durable root names. |
| A crash while the new root was being written (torn, or its fate unknown) | The new version whole, or the previous version whole. When the torn slot can be seen, the previous version comes with a rollback reported (most often `UncleanStop`), and commits wait for `accept_rollback`. |
| Any point | Never a mix of two versions, and never bytes that fail their CRC: every tree page and data page is checked against the CRC its parent holds at each read. |

Unlike a page region, a shadow region checks its own pages: a read returns bytes that match the CRC-32C their parent holds, or an error; bytes that fail their CRC are never returned. A rollback names the lost commit by version; it carries no log position, and a snapshot of the served version gives that version's (`log_position()`, [Format](./FORMAT.md) section 22). Replaying the caller's log from there recovers what the lost commit held. `version()` is normally the last commit, and a rollback serves the older root, so the log must be kept back to the log position of the commit before the last one (after an accept both slots hold the same root) ([guide](./GUIDE.md#18-shadow-paging-transactions-on-pages)).

Source: [`crates/store-io-format/src/shadow.rs`](../crates/store-io-format/src/shadow.rs) (the judge), [`crates/store-io-engine/src/shadow_txn.rs`](../crates/store-io-engine/src/shadow_txn.rs) (commit), [`shadow_open.rs`](../crates/store-io-engine/src/shadow_open.rs), [`shadow_accept.rs`](../crates/store-io-engine/src/shadow_accept.rs), [`shadow_state.rs`](../crates/store-io-engine/src/shadow_state.rs), [`shadow_map.rs`](../crates/store-io-engine/src/shadow_map.rs), [`shadow_region.rs`](../crates/store-io-engine/src/shadow_region.rs)


### Directory batches

`Directory::replace_batch` writes and flushes every new file (a full flush each), then renames each over its target in the batch's order, then flushes the directory once:

| Event | What the directory holds after a crash |
|---|---|
| `Ok` returned | Every file's new bytes, durably. |
| A crash, or an error, before the first rename (`BatchError::renamed` 0) | Every file's old bytes; a new file may be left under its temporary name (`<name>.sio-tmp`), never under its own, and the next `replace` of that name (alone or in a batch) removes it. |
| `PartlyApplied { done: n, cause }` (a local NTFS or ReFS volume: rename n+1 met a name another handle holds, `NameBusy`, or one it refuses access to, `AccessDenied`; `renamed` n > 0) | The first n files' new bytes, durably (flushed before the error returned); every other file's old bytes; every temporary file removed (best effort: another program may hold one). The handle is not poisoned. With n 0 the error is `NotWritten { cause }` and every file holds its old bytes. |
| A crash, or any other error, from the first rename on | Each file whole, old or new, never a mix of two versions, a short file, or a temporary file's bytes under the final name. Which files are new is not known: renames are durable only once the directory flush returns, so a file renamed before the crash may be old again after it. Before the crash, the first `renamed` files of the batch named their new bytes. |

**NTFS renames over a file in two steps:** the old file's name goes, then the new file gets it. A power cut between the two leaves the name on nothing. Seen on Windows Server, each state after a write of NTFS's journal rebuilt: with the journal written after each step, the POSIX rename, the older one and `MoveFileEx` (which Rust's `fs::rename` calls) all left the name gone after every rename, and `ReplaceFile` did with the journal merely busy. So on Windows a new file that goes over an old one, once written and flushed under `<name>.sio-tmp`, is first renamed to a free name, which is one step: the name, `.sio` and four characters computed from the name, as in `CURRENT.sio9pvx` for `CURRENT`. (Names that Windows takes for one file, `CURRENT` and `Current`, `Ä` and `ä`, have the same four.) Only a whole, flushed file ever has that name. After a crash:

- `CURRENT` is there: it is the old file or the new one, whole. A `CURRENT.sio9pvx` beside it means nothing; the next `replace` or `remove` of `CURRENT` removes it.
- `CURRENT` is gone and `CURRENT.sio9pvx` is there: that is the file, whole. `Directory::open` gives it its name, if the directory can be written and no other handle is changing it. `read` finds it under either name and changes nothing. The next `replace` or `remove` of the name finishes it first.

What follows from that, on Windows:

- After a crash a listing of the directory can show `CURRENT.sio9pvx` in place of `CURRENT`, until a `Directory` is opened there. store-io 0.8 and other programs do not know the name: for them `CURRENT` is missing.
- After a crash, open the directory once with store-io on Windows, and `replace` or `remove` there what you want changed, before anything else uses it: Linux, store-io 0.8 or another program. They remove `CURRENT` and leave `CURRENT.sio9pvx`, which the next open on Windows takes for the file.
- A file of your own is taken for one of these only if its name ends in `.sio` and exactly the four characters that belong to the name before them (one name in a million of that shape). `replace`, `read` and `remove` refuse such a name, on every system. If you have such a file from before 0.9, rename it with a tool of the system before you open the directory on Windows: there the open gives it the name before `.sio` if that is free, else the next change of that name deletes it. On Linux and macOS, where a rename is one step, it is only refused.

`swap_into` cannot do the same across two directories. It writes `store.sio.swapping` before the rename, a copy of the stamp of the copy it swaps in. That file without a store beside it means a swap cut short: `open` and `create` are refused (`NotWritten(SwapUnfinished)`) until the swap is run again with the same copy, which finishes it; another copy is refused. The copy is then the only store there is: keep it.

The batch is not atomic across files, and the order of its renames does not survive a crash: they become durable together, with the one directory flush. A failed write, length update or flush of a new file, and any failure from the first rename on, return `DurabilityUnknown` and poison the handle, as `replace` does, except a rename over a name another handle holds, or one it refuses access to, on a local NTFS or ReFS volume, which changed nothing: `NotWritten` with `NameBusy` or `AccessDenied` if no rename was done, else `PartlyApplied`, as in the table.

---

## 12. Untorn writes

*Untorn* is not *durable*: an untorn write is one the stack guarantees is never partially persisted after a power loss, and it still needs a durable completion or a barrier. store-io computes the largest untorn unit the evidence supports, and promises nothing when the evidence is incomplete:

| Path | Rule |
|---|---|
| Raw NVMe namespace (store-io's own access) | `base = AWUPF + 1` blocks. With NSABP set, `NAWUPF + 1` blocks (NAWUPF = 0 means "same as AWUPF"), with a boundary of `NABSPF + 1` blocks starting at block NABO (none when NABSPF = 0). A boundary that cannot hold the unit, or NABO beyond NABSPF, is a specification violation: `base` with no boundary is used and the violation is flagged. A namespace shared by several controllers without NSABP gets 1 block. The unit is rounded down to a power of two and capped at the maximum transfer. |
| Linux files and block devices | Only what the running kernel reports through `statx` (`STATX_WRITE_ATOMIC`), never the raw device fields. |
| Windows | The smaller of the file system's reported atomicity and the device's raw unit; nothing if either is unknown. |
| macOS, SATA, SAS, anything else | Nothing. |

No write path claims an untorn unit yet, so every receipt reports `untorn() == false`. Slots and the region table do not depend on untorn writes: their A/B layout tolerates any tear ([Format](./FORMAT.md), section 19; format 1: F13).

Source: [`crates/store-io-core/src/untorn.rs`](../crates/store-io-core/src/untorn.rs), [`crates/store-io-engine/src/io.rs`](../crates/store-io-engine/src/io.rs) (`receipt`)

---

## 13. How store-io is tested

### The deterministic simulator

`store-io-sim` is a platform backend that models one device, or several, and decides exactly what survives a crash. The same seed and the same calls give the same run, byte for byte, checked by a trace hash. It models:

- a volatile write cache, or a power-safe device; writes take effect when they complete, optionally in a seeded random order;
- flushes that persist exactly the flushed file's writes that completed before the flush was submitted, and its length (one file's flush carrying every file's writes is a setting, off by default); full flushes; durable-at-completion writes;
- directory entries that become durable only after a directory sync; blocks shared by a clone, holes, and NTFS's valid data length;
- direct-I/O alignment: a misaligned transfer completes with `EINVAL`;
- crashes that lose every cached write, keep every one, keep any chosen subset (up to 64 writes, enumerable bit by bit), keep, drop or tear each at random from the seed, or give each cached write its exact fate (kept, lost, or torn after so many blocks); tears are at logical-block granularity; then truncate files to their durable length, restore directories, release locks and invalidate handles;
- crash points: a probe before every step that can change what a crash leaves (each queue operation, and each create, rename, unlink, directory sync, allocation, length change, release and full flush) that can cut the power there, every later step and completion failing with `EIO` until the crash; a journaling file system's metadata commit (names and lengths durable early); a process dying with the machine up (its cache kept for the next flush);
- injected faults: a chosen write or flush failing; a failed flush that keeps or drops the cache (the second models the Linux behaviour in section 10); flushes that lie; short writes and reads; lost and misdirected writes; a failed directory sync; unreadable ranges; out of space; pages in the OS page cache; and random I/O errors at a given rate.

The engine's tests run on it: receipted appends survive every crash subset; a slot reads back old or new after every crash mode; a crash during a recycle leaves the old or the new generation; a release interrupted after its table update still frees the space; a failed flush poisons the store and success is never reported again; a short transfer is never success; receipts cover exactly the writes completed before their flush; a reopened store never vouches for an earlier open; a power-safe store never flushes unless a region forces data sync; a read-only open changes nothing; a directory replace leaves the old or the new file at every crash point.

The format's own tests tear a slot overwrite at every byte boundary and flip every single bit of a slot; none is ever accepted as a mixed or altered version.

### Crash enumeration (format 2)

Every change format 2 makes to the media is crashed at every point and judged against the spec's table of crash outcomes (`crates/store-io-engine/tests/format2_crash.rs`, `format2_crash_open.rs`, `format2_damage.rs`; the enumerator is `tests/format2_util/enumerate.rs`):

- **The operations**: create (three table sizes) and the create that takes over a crashed one, provisioning of each kind (page, append, slot, capped, from a reservation) and with a keyed fill into the space a released region left (its data must read as its fill), two provisionings committed to one table page, growth within and beyond capacity (also from a header already one extent ahead), release (also of a region of two extents), recycle, slot commit, `release_unavailable` (also of a region cut short), `accept_page_rollback` (also of two pages, and of a page whose region lists an extra extent), a clean close and `copy_store` (also from a format-1 source, and with `accept_stale_pages` from a stale one). Each is cut before every step it makes and once after it returns; at each point the writes still cached get every kept/lost combination (exhaustively up to ten, a structured sample past that) and each write is torn at its block boundaries (every one for writes of up to eight blocks, else the first, the middle and the last); where names and lengths matter (create, copy, provisioning, growth beyond capacity, release) each state is judged again with the file system's metadata made durable early.
- **What every state must show**: the operation's before or its after, never a third state, and every outcome the spec allows actually reached; once the operation has returned, only its after. The store's first open must agree with the open after power fails during that first open. Where the store is left writable and nothing is stale, the media must pass an independent audit: every page and region header decoded with the format crate alone, no two regions sharing a byte, free space the exact complement of what is allocated, the tags' charges adding up, a clean close recorded wherever a writable store closed. The open's own verdict (stale and lost pages, the volume record stale, the heal) must equal the format crate's judgement of the media, made without the engine.
- **The open's own writes** (the flush of a dead owner's cached writes, the heal of a torn metadata write, the replacement of a damaged volume copy, the volume record that marks the store open) are enumerated the same way from eleven starting states, among them three dead owners (a process gone with its writes cached) and a store opened read only that must write nothing.
- **Damage**: a table of 52 cases: each kind of damage the spec's judgement tells apart (torn, damaged in its header, garbage, blank, unreadable, an incompatible flag, a fork, a broken chain, a skipped or an older generation, misplaced, another page's or another store's copy, a copy holding another page, a newer format) on the slots where the spec distinguishes it, eight pairs across pairs, under three histories (after a clean close, a stop, and a crash straight after a page write): the open must reach exactly the spec's verdict, and every way out (the open itself, `accept_page_rollback`, `copy_store` with `accept_stale_pages`) must end in a store that opens writable and audits clean, or be refused as documented.

- **Shadow regions** (`format2_shadow_provision.rs`, `format2_shadow_commit.rs`, `format2_shadow_accept.rs`, `format2_shadow_copy.rs`): provisioning, commit and `accept_rollback` are enumerated the same way on a device that needs flushes, a power-safe one and one that tears writes at 512-byte sectors (so a header slot can be torn); release on the first and the last (also with a rollback reported); a commit over two map pages after a reopen, and `copy_store` with a power cut after each of its writes, on the first; every state must reopen to the old version or the new one, with exactly the data of the version served, and a torn root must come back as the rollback the spec names. A seeded model (`shadow_model.rs`) drives the engine through commits, snapshots, aborts, crashes inside commits and accepts, decay of either header slot or a tree page between opens, accepts and a release, and checks every open against the format crate's oracle of what may be served and what must be reported.

Together these judge about 13,600 crash states on every test run: about 12,500 from the operations above (most of them from creates of the larger table, whose crash points are sampled) and about 1,100 from shadow regions (1,074 enumerated, 11 cuts of a copy); the shadow model's seeded crashes come on top.

### Concurrency models

The flush domain, the append frontier, the per-region admission gate, the region map, the barrier over a store set, background pacing, read streams, the buffer pool's free lists and the Linux submit pool have [loom](https://crates.io/crates/loom) models, built only with `RUSTFLAGS="--cfg loom"` and run by a dedicated CI job (with at most three preemptions per execution). loom explores the interleavings of the modelled threads: two barriers racing, one of them failing; two appenders completing in either order; an operation racing a recycle.

### Compile-time guarantees

Rustdoc `compile_fail` tests show that an integer cannot be passed as a position, that positions and receipts cannot be built by hand, that a ticket is not a position and a receipt is not a ticket, and that a ticket cannot be copied. One compiling example beside them shows the valid forms.

### Real devices

The Windows backend has integration tests on NTFS and the Linux backend on the machine's own file system, and the simple API runs end to end on both; CI also runs the conformance and end-to-end tests on loop-mounted ext4 and XFS images with barriers on, and a copy that shares blocks (`CopyOptions::share`) on XFS with reflink and on btrfs, where every region's data must be cloned and each store's overwrite must leave the other's bytes: on XFS each store's next writable open must find the sharing in the extent map, its byte count within a block of the data cloned, and an unshare must end it for both; ext4 writes the copy instead. Linux tests read the actual mount options and accept kernel-dependent answers, because CI runners differ from development machines (GitHub's Ubuntu runners mount their root `nobarrier`, which store-io classes as `Unsafe`).

On Linux, CI replays a workload on a real ext4 and XFS through a `dm-log-writes` device (`tests/crash.rs`): appends, batches, page writes, slot commits, a submitter, provisioning, growth within and beyond capacity, recycle, release, and a repair after the container is cut short. A second workload, on a log of its own, changes whole files: a directory's files replaced, replaced in a batch and removed, and a store copied, exported, imported, exported straight into another store, copied and swapped in. It also writes pairs of records over two stores of one `StoreSet`, both on the logged device, where a flush of one can stand in for a missing flush of the other in the log, so the workload also asks each store whether it flushed (stores on two devices are crashed in the simulator). The device is rebuilt at every logged write, flush and mark, each state mounted (its journal recovered) and opened, and every acknowledgement passed by then must hold; subsets of the writes a cache could still lose are checked too. The same job records, and never asserts, whether a barrier through one file makes another file's unsynced writes durable on that file system (flush sharing per stack, [platforms](./PLATFORMS.md#flush-sharing-per-stack)). A `dm-error` job checks that the store stops at the first failed write or flush, and that every record it acknowledged reads back once the device is healed. The same workloads run on NTFS over a disk of the project's own that logs its writes (`logdisk/`, attached through Windows' iSCSI initiator), in a workflow of its own, not in every CI run. There every state that keeps the writes in order must hold every acknowledgement; of those that keep any part of a volatile cache, one where the file system's journal has a gap (a later page kept, an earlier one lost) may fail, and is then counted: only if it fails again when mounted again, and holds everything once that gap alone is closed. Any other failure fails the test. What was lost in such states: [platforms](./PLATFORMS.md#3-windows), limitations. A killed owner is tested on Windows itself (`crates/store-io-win/tests/kill.rs`): a process holding the ownership lock with 512 MiB of writes in flight is killed, and none of its writes lands over those of the owner that takes the lock next ([platforms](./PLATFORMS.md#3-windows)).

### Mutation testing

`dev/tools/mutate.py` holds a list of deliberate defects in the integrity code (each flush, barrier, poison, directory sync, generation bump, and each rule of the open's judgement), each paired with the tests that must catch it. A guard held in layers (an early refusal backed by a later one before any I/O, so removing either alone changes nothing) has a joint entry that removes every layer at once; a check no outside path can reach (behind a store-wide refusal that has its own entry), an invariant, or an exactness rule that loses nothing when broken is listed in the file with why it has no entry. The Mutation workflow runs the whole list (in eight shards) on every push to `main` or `dev` that touches the crates, and a defect that survives, or one that no longer applies, fails it.

### Fuzzing

Every decoder of bytes read from a disk or a file has a fuzz target (`fuzz/fuzz_targets/`, 14 of them). CI runs each for 60 s on every push. For 0.7 each also ran for 2 hours on Linux, about 16.5 billion runs in all, with no crash, hang or memory limit reached.

### Planned

These are on the [roadmap](../dev/ROADMAP.md) and the [later list](../dev/TODO.md):

- **Power-cut certification** (0.9, before the 1.0 API and format freeze): a rig that cuts the drive's own power while a second machine holds the log of acknowledgements (switching the whole machine off at the wall leaves the drive the power supply's hold-up time, often 10-20 ms, which can hide a drive that acknowledges flushes it has not done, so such a cut gives no certificate); at least 500 cycles per device class and 3,000 per certified model and firmware, with the rig logs published with the release. Until then, no store-io receipt has been checked against a real power cut.

Source: [`crates/store-io-sim/`](../crates/store-io-sim/), [`crates/store-io-engine/tests/`](../crates/store-io-engine/tests/), [`crates/store-io-format/src/slot.rs`](../crates/store-io-format/src/slot.rs) (tests), [`crates/store-io-engine/src/domain/mod.rs`](../crates/store-io-engine/src/domain/mod.rs), [`crates/store-io-engine/src/frontier.rs`](../crates/store-io-engine/src/frontier.rs), [`crates/store-io-engine/src/gate.rs`](../crates/store-io-engine/src/gate.rs), [`crates/store-io-buf/src/queue.rs`](../crates/store-io-buf/src/queue.rs), [`crates/store-io-buf/src/stack.rs`](../crates/store-io-buf/src/stack.rs), [`crates/store-io-engine/src/receipt.rs`](../crates/store-io-engine/src/receipt.rs) (compile-fail tests), [`.github/workflows/ci.yml`](../.github/workflows/ci.yml), [`tests/crash.rs`](../tests/crash.rs), [`dev/tools/mutate.py`](../dev/tools/mutate.py), [`.github/workflows/mutation.yml`](../.github/workflows/mutation.yml), [`dev/ROADMAP.md`](../dev/ROADMAP.md), [`dev/TODO.md`](../dev/TODO.md)

---

<div align="center"><sub>Apache-2.0 OR MIT &middot; &copy; 2026 James Gober</sub></div>
