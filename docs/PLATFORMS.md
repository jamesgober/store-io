# store-io &mdash; Platforms

> What store-io does on each operating system, and why: the system calls behind every durability primitive, how files are opened, locked, allocated and released, where the device evidence comes from, and what each backend cannot do yet. Windows, Linux and macOS have native backends; the deterministic simulator runs everywhere. Each section names the source it describes.

---

## Contents

1. [Backends at a glance](#1-backends-at-a-glance)
2. [Durability primitives per platform](#2-durability-primitives-per-platform)
3. [Windows](#3-windows)
4. [Linux](#4-linux)
5. [macOS](#5-macos)
6. [The simulator](#6-the-simulator)

---

## 1. Backends at a glance

| | Windows | Linux | macOS | Simulator |
|---|---|---|---|---|
| Crate | `store-io-win` | `store-io-posix` | `store-io-posix` (its `mac/` modules) | `store-io-sim` |
| Status | Native backend | Native backend (synchronous and io_uring tiers) | Native backend (synchronous) | Tests and conformance |
| Data I/O | Unbuffered overlapped `WriteFile` / `ReadFile`, reaped from a per-queue I/O completion port | `O_DIRECT` `pwrite` / `pread` (`pwritev2(RWF_DSYNC)` for a durable write), or io_uring | `pwrite` / `pread` (`F_NOCACHE` as a hint), one system call per operation | In-memory model of one device |
| Barrier | `NtFlushBuffersFileEx` data-sync on NTFS, `FlushFileBuffers` elsewhere | `fdatasync` | `F_FULLFSYNC` | Flush of the writes completed before it |
| Ownership lock | `LockFileEx` on a sentinel byte | Open-file-description lock | Open-file-description lock (macOS 14 and later), `flock` before | Per-file flag |

The `store-io` crate's native backend (`NativePlatform`, with the feature `engine`) is the Windows backend on Windows and `store-io-posix`'s `PosixPlatform` on Linux and macOS. On other targets the engine and the simulator build, but there is no native backend. Both native crates compile to empty shells on the operating systems they do not serve.

The engine above every backend is the same: it issues only block-aligned transfers from aligned pooled buffers, decides the durability class from the evidence a backend reports ([Durability](./DURABILITY.md)), and never retries a failed write or flush.

Source: [`src/lib.rs`](../src/lib.rs), [`crates/store-io-platform/src/lib.rs`](../crates/store-io-platform/src/lib.rs)

---

## 2. Durability primitives per platform

The engine asks a backend for ten things. The table lists what each backend does for each, and what it guarantees.

| Primitive | Used for | Windows | Linux | macOS | Guarantee |
|---|---|---|---|---|---|
| **Data flush** (`FlushData`) | Every barrier on a flush-required, unverified or unsafe store; metadata commits on those stores; on a power-safe store, a region that forces data sync | NTFS: `NtFlushBuffersFileEx(FLUSH_FLAGS_FILE_DATA_SYNC_ONLY)`. Other file systems: `FlushFileBuffers`. Chosen once when the file is opened. | `fdatasync` | `F_FULLFSYNC` (`fsync` on a volume that refused it: an overridden Unsafe store) | The file's written data, the metadata needed to read it back, and a device cache flush. Covers the writes that completed before it was submitted. |
| **Durable write** (`dsync`) | Every write on a power-safe store, except a new region's fill (plain writes, then a full flush) | The write, then the same data flush on the same handle, before the completion is reported. Never `FILE_FLAG_WRITE_THROUGH`. | Files: `pwritev2(RWF_DSYNC)`. Block devices: a plain `pwrite`, then `fdatasync`; on a ring, `RWF_DSYNC`. | `pwrite`, then `F_FULLFSYNC` (no class is power-safe on macOS, so the engine does not ask for it in practice) | The write is durable when it completes. |
| **Full flush** (`flush_all`) | Creating a store, the start of every writable open, provisioning, growth, unshare, copy, restore, directory-mode and exported files | `FlushFileBuffers` | `fsync` | `F_FULLFSYNC` | All data and metadata of the file, including its length, and a device cache flush. |
| **Directory flush** (`sync_dir`) | Creating a store, the start of every writable open, copying, checking or swapping a store, exported files, and in directory mode: open (one trial flush), replace, remove and `sync` | `FlushFileBuffers` on a directory handle opened with add-file access | `fsync` on the directory descriptor | `F_FULLFSYNC` on the directory descriptor | The directory's entries (create, rename, delete) are durable. An unsupported directory flush is an error, never success. |
| **Atomic replace** (`rename_replace`) | Directory-mode replace | `NtSetInformationFile(FileRenameInformationEx, REPLACE_IF_EXISTS \| POSIX_SEMANTICS)` on the open temporary file, into the directory's handle | `renameat` within the directory descriptor (no replace: `renameat2(RENAME_NOREPLACE)`, and where that is missing `linkat`, `fsync` of the directory, `unlinkat`) | `renameat` within the directory descriptor (no replace: `renameatx_np(RENAME_EXCL)`) | The target names the old or the new file, never neither; on Windows a crash may leave it on neither, since NTFS makes the change in two steps ([durability](./DURABILITY.md) says how store-io finishes it; `replaces_in_steps`). Durable only after the directory flush. |
| **Replace by name** (`renames_by_name`, `rename_replace_closed`) | A directory batch closes each new file once flushed | Not offered (renames go by handle: a batch keeps each new file open until its rename) | `renameat` within the directory descriptor | `renameat` within the directory descriptor | As `rename_replace`, with no handle open on the file. |
| **Ownership lock** (`lock_exclusive`) | Every writable open of a store, copy and swap; and briefly each change of a `Directory` | `LockFileEx(EXCLUSIVE \| FAIL_IMMEDIATELY)` on one byte at offset 2^63 &minus; 2 | `fcntl(F_OFD_SETLK, F_WRLCK)` over the whole file, on the I/O descriptor's open file description (`flock(LOCK_EX \| LOCK_NB)` before Linux 3.15) | `fcntl(F_OFD_SETLK, F_WRLCK)` over the whole file (macOS 14 and later); `flock(LOCK_EX \| LOCK_NB)` before | One owner at a time; released when the owner's handle (or process) goes away. |
| **Reader lock** (`lock_shared`) | Every read-only open of a store | `LockFileEx(FAIL_IMMEDIATELY)` (shared) on the same byte | `fcntl(F_OFD_SETLK, F_RDLCK)` over the whole file (`flock(LOCK_SH \| LOCK_NB)` before Linux 3.15) | `fcntl(F_OFD_SETLK, F_RDLCK)` over the whole file (macOS 14 and later); `flock(LOCK_SH \| LOCK_NB)` before | Any number of readers, on read-only handles; readers and the owner exclude each other. |
| **Coarse clock** (`monotonic_ms`) | `oldest_outstanding` queries only, never the I/O path (the commit clock pre-check below is a separate method) | `GetTickCount64` (10-16 ms resolution) | `clock_gettime(CLOCK_MONOTONIC_COARSE)` (one kernel tick, 1-10 ms) | `clock_gettime(CLOCK_UPTIME_RAW_APPROX)` (a value cached at context switch; stops in sleep) | Monotonic milliseconds, read from memory the kernel shares (on Linux through the vDSO where the architecture has one). |
| **Commit clock pre-check** (`coarse_clock`) | Commit barriers and power-safe commit writes on a store that did not ask for auto-tuning: whether the commit's activity mark (stored at most once a millisecond) is due, so that most commits read no fine clock (D-188) | None: every commit reads the fine clock | `clock_gettime(CLOCK_MONOTONIC_COARSE)` in nanoseconds | None: every commit reads the fine clock | The fine clock's origin, never ahead of it, normally at most one tick behind. A store whose `commit_quiet` is under 100 ms, or whose device group shares a scope with a store of unknown device, reads the fine clock at every commit. |

How the engine combines them: on a power-safe store every write is a durable write and a barrier issues nothing (but for a region that forces data sync, and a new region's fill); on every other class writes are plain and a barrier is one data flush shared between concurrent writers ([Durability](./DURABILITY.md), sections 7&ndash;8). No backend asks for FUA (forced unit access) writes directly: the Linux kernel may use FUA inside `RWF_DSYNC` as it chooses, the Windows backend never relies on write-through, whose FUA path is not certified, and macOS has no write-through primitive that flushes the drive.

**NUMA placement** (PLANNING R5.11; asked only through `StoreOptions::numa` (`NumaPolicy::DeviceNode`), never a durability primitive: it changes where buffers and the flush thread live, never bytes or durability, and never fails an open):

| | Windows | Linux | macOS | Simulator |
|---|---|---|---|---|
| Pool arena on the device's node | `VirtualAllocExNuma` (the node preferred when pages are first touched); a refused node falls back to `VirtualAlloc`, reported `Failed` | `mbind(MPOL_PREFERRED)` right after `mmap`, before any page is touched (the node first, another only when it has no free page); a refused node is reported `Failed` | `Unsupported` | the host's real placement (the pool is real memory) |
| Flush thread on the node's CPUs (`set_thread_node`) | `GetNumaNodeProcessorMaskEx`, then `SetThreadGroupAffinity`: the node's primary processor group only | `/sys/devices/system/node/nodeN/cpulist`, then `sched_setaffinity` | `Unsupported` (no thread placement) | recorded, answering as `World::set_thread_node_result` says (`Unsupported` by default) |

The device's node comes from the probe (`DeviceFacts::numa_node`: Windows `StorageDeviceNumaProperty`, Linux the nearest `numa_node` up the sysfs device path); a device that reports none places nothing (`NoNode`). On a one-node machine placement binds to the only node, which changes nothing. Checking where pages actually landed (`numa_maps`, `move_pages`) on a two-node machine is not yet done (`dev/TODO.md`).

Source: [`crates/store-io-win/src/queue.rs`](../crates/store-io-win/src/queue.rs), [`crates/store-io-win/src/file.rs`](../crates/store-io-win/src/file.rs), [`crates/store-io-win/src/dir.rs`](../crates/store-io-win/src/dir.rs), [`crates/store-io-win/src/lock.rs`](../crates/store-io-win/src/lock.rs), [`crates/store-io-posix/src/queue.rs`](../crates/store-io-posix/src/queue.rs), [`crates/store-io-posix/src/lock.rs`](../crates/store-io-posix/src/lock.rs), [`crates/store-io-posix/src/lib.rs`](../crates/store-io-posix/src/lib.rs), [`crates/store-io-posix/src/mac/`](../crates/store-io-posix/src/mac/)

---

## 3. Windows

### Files and directories

- **Data files** are opened `FILE_FLAG_NO_BUFFERING | FILE_FLAG_OVERLAPPED | FILE_FLAG_OPEN_REPARSE_POINT`, sharing read, write and delete with every other opener. Exclusivity comes from the ownership lock, never from share modes. A read-write handle has `GENERIC_READ | GENERIC_WRITE | DELETE`; a read-only handle only `GENERIC_READ`. A name that turns out to be a symlink, junction or directory is refused. New files are created with `CREATE_NEW`, so an existing file is never overwritten.
- **Directories** are opened with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT` and add-file access, which `FlushFileBuffers` needs; a reparse point is refused. Creating a directory creates one level and then flushes its parent, opened (following reparse points) with only `FILE_ADD_SUBDIRECTORY`, the right the create needed. The parent is flushed also when the directory already exists (an earlier attempt may have died before the flush), unless it cannot be opened for that, is write-protected, or cannot flush a directory (SMB, WSL shares). The directory is then opened once more by its path, or the call fails: its rights may refuse, or Win32 may find the path too long. For one the call made, the path must also give that same directory, and if this check or the parent's flush fails, it is removed again; without the right to delete, the empty directory stays.
- **A directory's path is looked up once**, when it is opened; to make a directory, its parent's path is looked up once, and the directory is made, opened and flushed through the parent's handle (its own path is then opened only to check that it leads there). Files are found, created, renamed and removed through the directory's handle (`NtCreateFile` and `NtSetInformationFile` with `RootDirectory`), and the listing and the free space are asked through it. So a junction, a `subst` drive or a mount point that is pointed elsewhere meanwhile changes nothing for an open directory, as on Linux and macOS. The folder itself can be made a junction or a mount point while it is open and still empty: it is not followed: opening, making, finding and removing files fail (`Io` with Windows error 4395 on every file system; in 0.9.1 it was 1921 on NTFS, 161 on ReFS of Windows Server 2022 and 4392 from a listing), and `swap_into` a folder turned so is refused, or `DurabilityUnknown` when it was turned during the rename. Windows is asked not to follow (`OBJ_DONT_REPARSE`); a version that does not know that (reported for the first release of Windows 10) opens the file and store-io checks the folder right after; a file made elsewhere by then is removed again, an empty folder made so can stay. The folder's own path may lead through junctions and mounted volumes: it is followed once, at the open. A store copy, an import and an export into a new store look the target's path up twice, first for the folder and then for the new store in it. If it is redirected between the two, the call fails, no receipt is given, no store is made, and an unfinished `store.sio.copying` can stay in the other folder. A copy can also leave its stamp, `store.sio.source`, in the folder it began in; the next copy or import there is then refused (`NotWritten(SwapPending)`) until you remove that file. Remove it only where no `store.sio` is beside it and you know that no swap was cut short. The kernel takes a name as it is, where Win32 would drop trailing dots and spaces or mean a device (`NUL`, `COM1`): no file is made with such a name or renamed to it. A file that has a device name already can still be read and removed by the backend (a `Directory` refuses these names altogether, as before).
- **Delete** opens the file with delete access and sets `FileDispositionInfoEx(DELETE | POSIX_SEMANTICS)`, so the name goes at once and open handles keep working.
- **A killed owner's lock waits for its writes.** The lock is on the store's own handle and a queue writes through handles of its own (below), so releasing the one does not by itself wait for the other. Observed, not documented by Microsoft: a killed process's lock is not free until its in-flight writes have completed or been cancelled. Tested (`tests/kill.rs`, run once in CI): a child holds the lock with 512 MiB of unbuffered writes in flight (in odd rounds all issued by threads that have since exited) and is killed; the new owner's writes, made the moment it holds the lock, are never overwritten by the dead owner's. On the dev box (Windows 11 build 26200, NTFS, a consumer NVMe drive), the same writes made at the kill without waiting for the lock were overwritten in 7 of 10 rounds at 512 MiB in flight, so the test can see a late write, and the median wait for the lock grew with what was in flight: 0.4 ms for 256 KiB, 1-5 ms for 32 MiB, 110-220 ms for 512 MiB (at worst 7.1 s).
- **Fallbacks are recorded, not silent.** Where the POSIX-semantics rename or delete is not supported, the backend falls back to the legacy information class (seen on exFAT, on a network share, and for a rename on ReFS of Windows Server 2022) and records that on the directory handle (`used_legacy_rename`, `used_legacy_delete`).

### The I/O queue

- Every queue owns its own I/O completion port. A file object can be tied to only one port, so each queue opens its own handle to a file with `ReOpenFile` (same file, no path lookup, `NO_BUFFERING | OVERLAPPED`) on first use and associates that handle with its port. Any number of queues can therefore write the same file, and each reaps only its own completions. The port sets no limit on running threads: with one, a thread that computes on after its I/O would keep the queue's next completion from another thread (up to 0.9.5 it was one). The handle belongs to the file: it closes with it (after the queue's last operation on it), so a queue never keeps a replaced or removed file, or its blocks, alive. A queue knows up to 64 files at once and lets an idle one go when it needs more.
- Each per-queue handle has `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS | FILE_SKIP_SET_EVENT_ON_HANDLE`: a `WriteFile` or `ReadFile` that succeeds at once is completed inline and queues no packet; `ERROR_IO_PENDING` means a packet will come. Any other immediate failure is reported as a failed *completion*, not as a refused submission, because the backend cannot prove such a request never reached the device. The engine treats it as durability unknown.
- Completions are reaped with `GetQueuedCompletionStatusEx`, waiting either `INFINITE` or not at all. No wait in the backend has a finite timeout.
- A data flush runs synchronously inside `submit`. The trailing flush of a durable write runs where its completion is observed.
- Dropping a queue with operations in flight cancels them (`CancelIoEx`) and waits for every completion packet before any buffer or handle is freed. If the port cannot be waited on, buffers and handles are leaked rather than freed under the kernel.
- **Idle.** An idle store makes no system calls and has no timers: none of its threads is switched in or runs a CPU cycle (checked in CI).

### Flushes

The data-flush primitive is chosen once, when a file is opened, from its file system and recorded on the handle: `NtFlushBuffersFileEx` with `FLUSH_FLAGS_FILE_DATA_SYNC_ONLY` on NTFS (data, the metadata needed to read it, and a device cache flush), and `FlushFileBuffers` on any other file system. A full flush is always `FlushFileBuffers`. Every flush goes through one synchronous (non-overlapped, unbuffered) handle per writable file, never through an overlapped I/O handle: on an overlapped handle a flush may return `STATUS_PENDING` and finish later, so a flush that returned would not prove anything. A pending status, should one ever appear, is an error. A durable write is the write followed by the data flush; durability at completion never depends on `FILE_FLAG_WRITE_THROUGH`. On a power-safe store this means every write also pays a flush call, which the device itself should complete without work.

### Space

- **Allocation** sets `FileAllocationInfo` and then `FileEndOfFileInfo` to the new length. It never calls `SetFileValidData`, which needs a privilege and would expose stale clusters; the engine fills new space with sequential direct writes, which moves the valid data length forward with them.
- **Release** trims the region's data area in place (`FSCTL_FILE_LEVEL_TRIM`): the clusters stay allocated to the container and the device may discard their contents. The engine never deallocates on Windows, because that needs the file marked sparse (`FSCTL_SET_SPARSE`) for good, and a sparse file may allocate on overwrite, which would cost the store its power-safe class. A trim the volume does not support is not an error: the space simply stays as it was, and later provisioning refills it before reuse. The backend still implements deallocation (`FSCTL_SET_ZERO_DATA` on a sparse file) for callers of the platform layer.
- **Range state** for provisioning checks: whether the range lies below the valid data length, from `FSCTL_QUERY_FILE_REGIONS` (NTFS answers only the cached-data query, and reports `Unknown` if it refuses or truncates the answer). Page-cache residency is reported as zero, because every handle the backend opens bypasses the cache. Unwritten and shared extents are `Unknown`: there is no unprivileged NTFS query for them.

### The probe

Everything runs unprivileged. The physical drive is opened with desired access 0, which `IOCTL_STORAGE_QUERY_PROPERTY` accepts for a standard user. Every answer is parsed as untrusted bytes with bounds checks; what cannot be read stays unknown and is listed as missing.

| Fact | Source |
|---|---|
| File system | `GetVolumeInformationByHandleW` (NTFS, ReFS, FAT/exFAT, other) |
| Direct I/O honoured, copy-on-write | Known for NTFS only (yes, and no) |
| Directory flush supported | One real `FlushFileBuffers` on the store directory |
| Compressed, encrypted, sparse, cloud placeholder | The file's attributes (`FileAttributeTagInfo`) |
| A folder that a cloud program syncs | `CfGetSyncRootInfoByHandle` on the store's directory, from `cldapi.dll`, loaded when first asked; where the library or the answer is missing, not known. Windows Server 2022 and 2025 do not answer on a volume where no program has registered a folder yet (seen on GitHub's runners, 2026-12-31) |
| Logical sector, atomicity, alignment | `FileStorageInfo` (`FILE_STORAGE_INFO`) |
| Network share or RAM disk | The drive type of the volume (by its GUID path, else its mount point) |
| Disks behind the volume | `IOCTL_STORAGE_GET_DEVICE_NUMBER`, and every extent from `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` |
| Flush support, user power protection, cache type and state, FUA | `StorageDeviceWriteCacheProperty` |
| Logical and physical sector | `StorageAccessAlignmentProperty` |
| Bus, largest transfer | `StorageAdapterProperty`, `StorageDeviceProperty` |
| Model, firmware | `StorageDeviceProperty`, then NVMe Identify |
| NUMA node | `StorageDeviceNumaProperty` |
| NVMe: volatile cache present, AWUPF, multiple controllers | Identify Controller (CNS 01h); AWUPF dropped when namespace 1 is not the disk's (below) |
| NVMe: atomic fields, LBA size, preferred write granularity | Identify Namespace (CNS 00h) for namespace 1, used only when its size (NSZE times its LBA size) is the disk's length (`IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`) |
| NVMe: volatile cache enabled | Get Features, Volatile Write Cache (FID 06h) |
| NVMe: backup failed | SMART / Health log (LID 02h), critical warning bit 4 |
| Hypervisor | The disk's model string and bus (a virtual-disk model or bus) |

How the evidence maps: the OS is taken to pass flushes when the class driver reports flush support and user power protection is off. "Turn off write-cache buffer flushing" (user power protection) or no flush support makes the device `Unsafe`. On NVMe, the device's own Identify data overrides the class driver's view of the cache. The hypervisor is judged from the disk, not the CPU: Windows runs under Hyper-V as the root partition whenever virtualisation-based security is on, so a CPU hypervisor bit would misreport most physical Windows 11 machines.

A volume on several disks (spanned, striped or mirrored) is as durable as the weakest of them: every disk is asked, a cache, a failed backup or a dropped flush of any counts, and a disk that cannot be asked leaves the volume `Unverified` at best. No atomic unit is claimed for it, and the model and firmware are named only where the disks share them. In 0.3.0 to 0.9.1 only the first disk was asked. A storage space is one disk to Windows, which does not say here what lies under it.

While a `PowerSafe` store is open its drives' health logs are read again ([Durability](./DURABILITY.md), section 11), as an ordinary user like the rest.

The write-cache property query makes the class driver send one device cache flush, so probing is not free of I/O.

### Known limitations

- **In 0.3.0 to 0.9.0, do not redirect the path of a folder while it is open** (fixed in 0.9.1). There, a `Directory`, an export to files (`FileSink`), the last steps of a store copy and `swap_into` find each file by the folder's path, but flush the folder they opened first. If a junction, a `subst` drive or a mount point on that path is pointed elsewhere meanwhile, what they do next goes to the other folder, whose device was not checked, and a receipt may not cover it. Close the `Directory` before you redirect its path, and open it again after. Reads and writes in a store that is already open are not affected.
- **NVMe namespace 1 only.** Identify Namespace is asked for namespace 1 (the disk's handle does not report its namespace id), and the answer is used only when that namespace is exactly the disk's size. On a drive whose volume lives in another namespace of a different size, no atomic-write evidence is used (AWUPF included, so no untorn unit) and the LBA size comes from the class driver; two namespaces of one size cannot be told apart.
- **NVMe over fabrics.** No Windows bus type in the SDK names an NVMe-over-fabrics initiator; one that reports the NVMe bus type would be classed as a local NVMe drive.
- **No storage-stack walk.** The layers below the volume (BitLocker, other filter drivers) are not inspected, and `Stack` is always reported missing. No power-cut certificate counts on Windows until they are. A Storage Spaces disk is reported as a pool layer (`StoragePool`, `Unverified`); its pool's own disks are not probed.
- **No certified fast write path.** Write-through (FUA) writes are not used until a power-cut rig can certify or rule them out (0.9).
- **On NTFS, on a drive with a volatile write cache, store-io cannot promise acknowledged data after every power cut.** Such a cache may keep a later write and lose an earlier one that no flush had covered yet. The replay below rebuilds states of that kind on NTFS. Most of them hold everything, though at single moments most did not. These lost something, all of them states with a later page of the file system's journal kept and an earlier one lost:
  - Names or lengths made shortly before the cut had gone back, though a flush of them had returned. A container that goes back to an earlier length loses everything past it, flushed records included; store-io then refuses the region. In some states the container could not be read at all.
  - In some, the store opened and every byte was right, but the file system counted the container's space as free. Once the volume was filled with another file, acknowledged bytes were overwritten.
  - A file replaced, or a store put in place by `swap_into`, shortly before the cut was the old one again, or gone. An old store is whole, and its records' checksums pass.
  - In a few where only some pages of one write had arrived, acknowledged bytes were already overwritten when the store was first opened.

  At the one moment looked at closely, no volume whose container had lost its length or its space was marked as needing a check. store-io checks its own structures, slots and shadow regions, and refuses what does not match. In append regions, page regions and the files of a `Directory` another file's bytes could be returned as yours; a checksum in your own records lets you notice. These are rebuilt states, on GitHub's Windows Server runner, and the filling was tried at one moment of one recorded log; no real drive was cut, and how often one leaves such a state is not known. A drive with power-loss protection helps, since its cache survives the cut; with the drive's write cache switched off, a write is on the medium before it is reported complete. On ext4 and XFS the replay checks a sample of such states in every CI run, and all of them pass.
- **What to do about it, on such a drive:**
  - *Before.* Create a store at the size it will need (provision its regions at full size, or take the room with `reserve_for`), and keep another copy of anything you put into it in the first moments. If it must grow, grow it early and in big steps, not a little with each piece of work. In six runs of the replay with a store at its full length before the first record, five lost something, all within 20 ms after the store was made; no state checked in the 11 seconds after that did. The states are a sample, so that is less risk, not none.
  - *After a power cut, for a store made or grown in the last minute before it.* (The losses seen came within half a second; a minute is a margin, not a measured limit.) Do this even if the store opens and reads well:
    1. Copy its directory to another volume before you open the store for writing, and before anything else writes to this one.
    2. Run `chkdsk` without `/f`, which only reads. At the moment looked at closely it found a problem in every state where acknowledged bytes were or came to be overwritten, but not in every one that had lost a length: a clean answer proves nothing.
    3. If it found a problem, repair the volume only now that the copy is safe (in two such states `chkdsk /f` left the container empty), check the copy, and go on with the copy.
  - *After a power cut, for a file replaced or removed, or a store swapped in, shortly before it.* It may be the old one again, and nothing in it says so. Keep a version number in the file or a slot, and what it should be somewhere else, and compare.
  - *For everything else.* Open it as usual: store-io checks what it can, and your records' own checksums tell the rest.
- **The crash replay on NTFS is not part of every CI run.** Windows has no write log like Linux's `dm-log-writes`, so a small disk of the project's own (`logdisk/`), attached through Windows' iSCSI initiator, logs what NTFS writes and flushes. The two workloads of the replay on ext4 and XFS (`tests/crash.rs`) run on it, and a third with a store at its full length from the start. NTFS mounts the states and they are checked, on GitHub's Windows Server runner, when the workflow is started for it: every state that keeps the writes in their order, and a sample of those that lose part of the cache. The disk also logs when its cache took a write, and a flush covers only writes that were answered before it was sent, so the states include one where a later write is durable by itself and an earlier one is lost, or the other way round, and some where a write is torn. Every state that keeps the writes in their order holds every acknowledgement. An accept and a crashed create are enumerated only in the simulator, as on Linux.
- **Released space is not returned to the file system.** A release trims the region's data extents in place (`FSCTL_FILE_LEVEL_TRIM`, a hint the device may ignore). It never deallocates: that would make the container a sparse file for good, and a sparse file may allocate on overwrite, which costs the store its power-safe class. The space stays allocated in the container with undefined contents, and any later region it fits reuses it ([the format](./FORMAT.md), section 17).
- **Page cache, unwritten and shared extents are unknown** (`PageCache` always missing).
- **Direct I/O and copy-on-write are known only on NTFS.** ReFS is `Unverified` (`FsUnqualified`); FAT and exFAT are `Unsafe`.
- **Paths.** The store directory is opened by its path, the files through its handle. Reparse points are refused for the store directory itself and the file, not for the directories above it.
- **Legacy fallbacks** for rename and delete are recorded on the directory handle but not shown in the device report.

Source: [`crates/store-io-win/src/`](../crates/store-io-win/src/) (`lib.rs`, `file.rs`, `dir.rs`, `queue.rs`, `lock.rs`, `alloc.rs`, `sys.rs`, `probe/`), [`crates/store-io-win/tests/ntfs.rs`](../crates/store-io-win/tests/ntfs.rs), [`crates/store-io-win/tests/kill.rs`](../crates/store-io-win/tests/kill.rs), [`dev/TODO.md`](../dev/TODO.md)

---

## 4. Linux

### Files and directories

- **Data files** are opened `O_RDWR | O_DIRECT | O_CLOEXEC | O_NOFOLLOW` (read-only: `O_RDONLY | O_DIRECT | O_CLOEXEC | O_NOFOLLOW`) *relative to the store directory's descriptor*: with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` on Linux 5.6 and later, and `openat` otherwise. The name is always a single validated path component, so nothing can escape the directory or follow a symlink. Anything that resolves to neither a regular file nor a block device is refused.
- **New files** are created `O_CREAT | O_EXCL` with mode 0600; **directories** with mode 0700, followed by an `fsync` of the parent (the directory's `..`; where the caller may not read the parent, an `fsync` of the directory itself, which commits the transaction holding its entry, and `syncfs` of its file system), also when the directory already exists (an earlier attempt may have died before the sync), unless that file system cannot sync a directory at all. A directory the call made is removed again if that fails, when it is still the one made. One level is created.
- **Directories** are held as real `O_RDONLY | O_DIRECTORY` descriptors (never `O_PATH`), because `fsync` needs an open file. Rename and unlink are `renameat` and `unlinkat` relative to that descriptor.
- An open interrupted by `EINTR`, or by `openat2`'s `EAGAIN` when a rename races the confinement check, is retried up to 64 times and counted. Data calls are never retried.

### The I/O queue

Linux has two tiers, chosen by `StoreOptions::linux_tier` and named in `StoreReport::io` with the reason:

- **`Auto`** (the default) uses io_uring when the kernel accepts both of store-io's ring flavours, so Linux 6.1 or later. The probe's lasting answers are kept for the process; a refusal for want of resources is probed again next time. Otherwise it uses the synchronous tier: on a kernel without the needed setup flags, with `kernel.io_uring_disabled` set, under a seccomp or container policy that refuses `io_uring_setup`, or when the process is short of descriptors or locked memory. Under `Auto`, a queue whose ring is refused later is synchronous too, and `Store::io_path()` counts it (`StoreReport::io` is as of create or open). This covers a lack of descriptors or memory (`EMFILE`, `ENFILE`, `ENOMEM`, `EAGAIN`) and a filter installed since the probe (`EPERM`, `EACCES`, `ENOSYS`). Any other refusal fails the call that needed the queue.
- **`Uring`** asks for io_uring and fails the store's creation where the kernel refuses its rings. A ring refused later (a `Submitter`'s, a parallel lane's) is an error for what needed it (a parallel lane's operations then run one at a time), and `Store::io_path()` counts it.
- **`Sync`** uses no io_uring: one synchronous system call per operation, as in 0.3 (calls with several buffers run on the submit pool's threads).

**io_uring tier.** store-io binds io_uring itself (no third-party crate):

- **Setup.**
  - Every ring starts disabled. It is restricted to reads, writes, NOP and cancel, then enabled. Nothing that always runs on the kernel's worker threads (`FSYNC`, `FALLOCATE`, `OPENAT`, ...) can be submitted to it.
  - A `Submitter`'s ring belongs to its thread: `SINGLE_ISSUER | DEFER_TASKRUN` (Linux 6.1 and later), and its completions run only when that thread asks.
  - Queues that keep several operations in flight get rings: a `Submitter`'s, and the blocking API's parallel lanes (shared rings, `SUBMIT_ALL`, Linux 5.18 and later), which any thread may borrow for one call. A blocking call that runs one operation at a time and waits for it does that operation inline with one system call, on this tier too: a ring round trip for a lone operation costs more than the call itself.
  - Each ring holds two descriptors, the ring and an eventfd for its waker.
- **Never on io-wq.** Every read and write carries `RWF_NOWAIT`, so nothing ever runs on io-wq. When the kernel would block (`EAGAIN`), cannot honour NOWAIT for the file (`EOPNOTSUPP`), or transfers short, the rest is finished by one ordinary `pwrite`, `pwritev2(RWF_DSYNC)` or `pread` call on the thread that collects the completion. These fallbacks are counted (`Store::io_path()`, its `fallbacks`); they are never failures.
- **Lost completions.** A completion the queue does not expect, or one the kernel could not keep (`EBADR`, the overflow counter), ends the queue. Everything in flight fails, and the engine treats a write among them as durability unknown and poisons the store. Their buffers are never freed, since the kernel may still write to them.
- **Durable writes.** A durable write on a power-safe store is a `RWF_DSYNC` write, which on a ring is a FUA write. A lone durable write runs inline, as on the synchronous tier: on a raw block device, a plain write followed by one `fdatasync` there (see Flushes below). A data flush is the synchronous `fdatasync`, completed inside `submit`.
- **Drop.** Dropping a queue waits for every operation it holds.
- **Idle.** An idle store makes no system calls and has no timers (checked in CI).

**Synchronous tier.** `submit` performs the operation with one system call (`pwrite`, `pwritev2(RWF_DSYNC)`, `pread` or `fdatasync`) and stores its completion in a fixed ring sized by the queue depth: no thread hop, no timer, no allocation, and `wait` never waits. Queues asked to run operations concurrently (a `Submitter`'s, and the blocking API's parallel lanes for multi-buffer calls) hand them to a small worker pool (`StoreOptions::submit_pool_threads`) instead.

A short transfer the queue hands back is never retried by the engine (it is durability unknown, and the store stops); on a ring, a NOWAIT transfer cut short is first finished by the queue itself, as above. `EINTR` from a data call is returned as the result.

**Misaligned direct writes.** The backend does not check alignment; the kernel does. Older kernels refuse a misaligned `O_DIRECT` write with `EINVAL`. Newer kernels may instead complete it through the page cache, write it back and drop those pages, as a CI runner on kernel 6.17 does. The engine only ever issues block-aligned transfers from aligned buffers, so neither path is taken in normal use; the backend's tests accept both answers and check that the bytes land exactly where they were aimed.

### Flushes and durable writes

A data flush is `fdatasync`; a full flush is `fsync`. A durable write on a file is `pwritev2` with `RWF_DSYNC`. On a raw block device the kernel's synchronous `RWF_DSYNC` path issues both a FUA write and a cache flush, so there the backend writes plainly and follows a complete write with one `fdatasync`.

### Flush sharing per stack

Whether a flush of one file also makes another file's unsynced writes durable is the file system's and the kernel's behaviour, not store-io's (MDEV-03 (b)). store-io never relies on it: a barrier flushes the store's own container, and a receipt never depends on a flush made through another file. It is measured anyway, so that a layer writing several files knows what its stack does with a file it did not sync.

The crash-replay job measures it on a `dm-log-writes` log of its own (`tests/crash.rs`, `flush_probe_write` and `flush_probe_replay`). Each round first syncs G's starting data on its own. Then (1) G's blocks are overwritten in place and G is extended, with no sync, followed by a barrier through another file F; and (2) a new G is created and written, with no sync of its own or of its directory, followed by a barrier through F. The device is rebuilt at the mark logged after each barrier and mounted as after a power cut, and what G holds there is recorded: present, absent, partial, or (a new G) its name or length without its data. Two forms of barrier are tried: F's allocated blocks overwritten and then `fdatasync` (the form a store's barrier takes), and F extended and then `fdatasync` (which also commits the journal). The outcomes are printed as a table in the job's log and summary and are never asserted. The step fails only if the probe cannot run: a mark is missing, a state does not mount, or a write synced on its own file (G's starting data, F's barrier write) is not found after its sync.

G's writes are ordinary buffered writes, so the probe asks whether the file system writes another file's dirty pages back as part of F's barrier. Writes already sent to the device (direct I/O, as a store's) and not yet flushed are another question: a device flush covers every write that completed on the device before it, whichever file it belongs to.

| Stack | (1) G overwritten in place | (1) G extended | (2) G created |
|---|---|---|---|
| ext4 (default `data=ordered`), Linux 7.0.0-1021-aws | absent | absent | F overwritten: absent, no name. F extended: name only, empty |
| XFS, Linux 7.0.0-1024-azure | absent | absent | F overwritten: absent, no name. F extended: name only, empty |
| Other kernels (the `kernels` job) | not measured: that job has no `dm-log-writes` | not measured | not measured |
| NTFS, Windows Server (GitHub's runner) | absent | the length, its data zeros | the name and the length, its data zeros |
| btrfs, F2FS, bcachefs, ReFS, APFS | not measured | not measured | not measured |

A cell is one run on one kernel, not a promise: a write the kernel happens to write back on its own before the mark counts as present. The cells for ext4 and XFS are from CI run 51923159585 (2026-12-26), those for NTFS from the replay in section 3 (`FlushFileBuffers` in place of `fdatasync`), and where a cell names no form of F's barrier, both forms gave the same outcome. Every later run prints its own table: for ext4 and XFS in the crash-replay jobs, step "Flush sharing per stack (recorded, not asserted)", for NTFS in the workflow "NTFS on a logged disk", job "probe". On all three a barrier through F made none of G's data durable: on ext4 and XFS at most a new G's name, on NTFS names and lengths too, so there a file can have its full length and hold zeros. Where a new G's data is absent, a layer that writes a file and relies on a flush of another needs its own sync of that file (and of its directory, for the name).

### Ownership lock

The lock is `fcntl(F_OFD_SETLK)` with a write lock over the whole file, taken on a `dup` of the very descriptor used for I/O, so it belongs to that open file description. Closing the store releases it explicitly, after every operation of the store has finished. If the owner is killed instead, it goes only with the last reference to the description, including the references the kernel holds for in-flight I/O, so no successor writes before a dead owner's last write has landed. A classic POSIX `F_SETLK` is never used, because any `close()` of any descriptor for the inode would drop it. Before Linux 3.15 (no OFD locks) the backend falls back to `flock(LOCK_EX | LOCK_NB)`, which has the same ownership. A write lock needs a writable descriptor. A read-only store open therefore takes a read lock (`F_RDLCK`, or `LOCK_SH`) on its read-only descriptor instead: readers share it, and it conflicts with the owner's write lock.

### Space

- **Allocation** is `fallocate` with mode 0 from the current size to the new size: real blocks, allocated as unwritten extents that read as zeros (never another file's data), and the size grows with them. It never truncates. Space inside the file that was released before (a new region over it, or growth into it) is allocated again with `FALLOC_FL_KEEP_SIZE`. The engine then converts the extents to written ones with direct writes.
- **Sharing** a range with another file (a copy that shares blocks) is `ioctl(FICLONERANGE)`; ending it (`unshare`) is `fallocate(FALLOC_FL_UNSHARE_RANGE | FALLOC_FL_KEEP_SIZE)`.
- **Release** is `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)`. Trim in place is not available for Linux files and reports `EOPNOTSUPP`.
- **Range state** for provisioning checks: `FS_IOC_FIEMAP` (with `FIEMAP_FLAG_SYNC`, a fixed buffer of 32 extents per call, at most 2^20 calls) reports any unwritten, delayed, unknown-location or missing extent as *unwritten*, and any shared (reflinked) extent as *shared*; both are `Unknown` where the file system has no extent map or the file has more extents than those calls can list, and *shared* also where the file system is not known to mark shared extents. `cachestat(2)` (Linux 6.5) reports pages of the range in the page cache, which would mean a buffered reader has the file open; it is `Unknown` before 6.5.

### The probe

The probe is unprivileged, never writes a file, and parses every sysfs, procfs and device byte as hostile input.

| Fact | Source |
|---|---|
| Kernel version, hypervisor hints | `uname` release |
| Direct-I/O memory and offset alignment; direct I/O unsupported (offset alignment 0) | `statx` `STATX_DIOALIGN` (6.1) |
| Atomic write unit | `statx` `STATX_WRITE_ATOMIC` (6.11) |
| Compressed or encrypted file | `statx` attributes; `FS_IOC_GETFLAGS` |
| Data journaling on the file (`+j`) | `FS_IOC_GETFLAGS` |
| File system kind | `fstatfs` magic, refined by the mount's type in `/proc/self/mountinfo` |
| The mount | `/proc/self/mountinfo`, by `statx` mount id, else by device number and the longest matching mount point |
| Mount options | `mountinfo` per-mount and superblock options; for ext4 also `/proc/fs/ext4/<dev>/options`, which prints effective defaults such as `barrier` |
| Storage stack | A walk of `/sys/dev/block/<major>:<minor>` through partitions, device-mapper (crypt, VDO, LVM linear, thin, snapshot, cache and writecache, multipath; classified by name and uuid), MD (level, consistency policy, write-behind backlog), loop and bcache, down to every leaf disk (at most 1,024 nodes and 16 layers) |
| Cache mode, FUA, block sizes, minimum I/O, largest transfer, NUMA node, bus | Each leaf's `queue/` attributes and sysfs path; for NVMe, every controller's `transport` (the controller itself, or each controller of a multipath subsystem); for SCSI, the host's driver (`/sys/class/scsi_host/hostN/proc_name`) |
| NVMe cache presence and state, atomic fields, model, firmware, health | NVMe admin commands through `/dev/<namespace>` or `/dev/<controller>`, whichever opens: Identify Controller, Identify Namespace (the namespace id from sysfs), Get Features (volatile write cache), SMART / Health log |
| Hypervisor | DMI vendor and product, `/sys/hypervisor/type`, the CPU `hypervisor` flag, vmbus and virtio devices, a WSL kernel release |
| Page-cache query available | A `cachestat` call |

How the evidence maps: the OS is taken to pass flushes when `queue/write_cache` reads `write back` on the leaf and on every device above it, since the block layer drops a flush at the first queue that takes none (a volume keeps the mode its disks had when it was set up, so a cache turned on later gets no flush through it: deactivate and activate the volume again, or write `write back` to its own `queue/write_cache`). A disk that reports no volatile cache needs none itself: under a volume whose own queue reads `write back`, a flush that reaches the volume's driver has reached everything that may hold a write, unless a layer further down that may hold writes itself (a thin or VDO pool, dm-integrity, bcache, one of unknown kind) sits below a queue that takes none.

A store over several disks (an MD array, a logical volume across disks, an XFS log or realtime device) is as durable as its weakest member: the cache facts of the member the decision trusts least stand for all, and a refused bus or a failed backup of any member counts. Block sizes are the largest any member has, the largest transfer is the smallest, no device atomic unit is claimed, and the model and firmware are named only where all members share them.

While a `PowerSafe` store is open the health logs of all its drives are read again ([Durability](./DURABILITY.md), section 11). Linux checks `CAP_SYS_ADMIN` at every read of the log.

Copy-on-write is known from the file system kind (btrfs, ZFS and bcachefs yes; ext4, XFS, F2FS, FAT, tmpfs, ntfs3 no). The full-flush and directory-flush primitives are assumed for local file systems rather than tested.

### Known limitations

- **io_uring needs Linux 6.1 or later.** Both ring flavours must be accepted (a `Submitter`'s needs 6.1, the shared ones 5.18), so on older kernels every queue is synchronous under `Auto`, and `Uring` is refused.
- **A direct descriptor** (`StoreOptions::register_file`, on by default: reads 1.03x to 1.08x, of an unregistered ring, G3d in CI; writes take the unregistered path): a `Submitter`'s ring registers a read-only twin of the container as a direct descriptor while the ring is still disabled, and only reads of that file use it. The twin is a second open file description (opened `O_RDONLY|O_DIRECT` through `/proc/thread-self/fd`, checked to be the same inode, and only once a ring is made). Why: the store's lock lives on the store's own description and is released at its last reference. A write in flight holds a reference to the description it was issued on, so writes stay on the store's own: a dead owner's write keeps the store locked until it lands, and no successor writes before it. A ring's file table holding the store's own description would instead keep the store locked after its process died until the ring's teardown finished; the twin holds no lock, and cannot write. It does keep the file open: after a killed process, until the kernel's ring teardown has run (milliseconds), the container's file system or block device can still be busy (`umount` returning `EBUSY`), and an unlinked container's space comes back then. A refusal (no `/proc`, a failed open of the twin) is counted in `Store::io_path()`, never an error.
- **No registered buffers.** A read into an io_uring registered buffer (`READ_FIXED`) never completes on at least Linux 6.5.0 and 6.6.0 (seen fine on 6.1.0 and from 6.6.15 and 6.7; the versions between were not tested; CI VMs, 2026-10-19), and the process holding it can then not exit. Nothing a ring can probe tells those kernels apart (distribution kernels carry backported io_uring under older version numbers), so store-io never registers buffers, and its rings refuse the fixed-buffer opcodes.
- **Trim in place is unsupported** on files (`EOPNOTSUPP`).
- **Device facts need the device node.** The volatile-cache presence, its enabled state, the atomic-write fields and the health log come only from NVMe admin commands, through a device node an unprivileged user usually cannot open. Without them a device can be at most `FlushRequired`; power-safe needs readable Identify and SMART data. (A certificate on store-io's list, none yet, stands in for the cache report only, never for the health log.) SATA and SAS cache presence is not read at all.
- **An unknown layer.** A device-mapper target or MD level the walk does not know, any other driver built from disks (DRBD is also refused as remote), and any bcache (its mode can change while the store is open) list `Stack` as missing. Such a store is never `PowerSafe`; it is `FlushRequired` where flushes pass, else `Unverified`.
- **LVM RAID.** Whether a RAID volume of LVM's has parity needs `dmsetup`, which needs root, so its level is treated as an unknown layer. An LVM RAID 4/5/6 volume without a journal therefore opens as `FlushRequired` and is not refused for its write hole as the same MD array is: check the level yourself (`lvs -o segtype`).
- **An unread disk.** A member the walk cannot reach (a link it cannot follow, an array that lists none, more than 1,024 devices or 16 layers), an ext4 journal on another device, or an XFS log or realtime device that cannot be found: nothing is known of that disk, so the store is `Unverified`.
- **Anonymous devices.** btrfs, overlay, network and FUSE mounts have no block device to walk from, so the stack and device facts are missing. (btrfs lists its member disks in sysfs; they are read only so that stores on one disk pace together.)
- **An NVMe controller without a `transport` attribute** (old kernels) leaves the bus unknown and the namespace's Identify and SMART data unused, so such a drive is at most `FlushRequired`.
- **Device-mapper targets** are inferred from names and uuids (reading the target table needs root); an unrecognised one marks the stack uncertain. An MD parity array whose consistency policy cannot be read is treated as having a write hole.
- **Virtual machines.** Any detected hypervisor makes the device `Unverified`, so cloud and CI virtual machines need an attestation or an override. GitHub's Ubuntu runners also mount their root file system `nobarrier`, which is `Unsafe`.
- **Kernel features by version:** `openat2` 5.6, OFD locks 3.15, `statx` direct-I/O alignment 6.1, `cachestat` 6.5, `statx` atomic-write fields 6.11. Older kernels lose the corresponding evidence or confinement, as described above. No kernel-specific bug rules exist yet.
- **Not yet measured** (planned, once the hardware in the [later list](../dev/TODO.md) exists): whether the lock is released only after a crashed owner's in-flight writes, across kernels; FUA writes against write plus flush; how often concurrent writers of one store share a flush on bare metal (the flush domain, not the flush sharing across files above).
- **Paths.** Only the container's name is confined; the store directory itself is opened by path, following symlinks.

Source: [`crates/store-io-posix/src/`](../crates/store-io-posix/src/) (`lib.rs`, `file.rs`, `dir.rs`, `queue.rs`, `lock.rs`, `alloc.rs`, `sys.rs`, `probe/`), [`crates/store-io-posix/tests/linux.rs`](../crates/store-io-posix/tests/linux.rs), [`tests/crash.rs`](../tests/crash.rs) (flush sharing), [`dev/ROADMAP.md`](../dev/ROADMAP.md), [`dev/TODO.md`](../dev/TODO.md)

---

## 5. macOS

The macOS backend is `store-io-posix`'s `mac/` modules (D-133, D-134): the POSIX calls it shares with the Linux backend (`posix.rs`, the queue's executor, the submit pool), and its own files, directories, locks, space, flush state and probe. Nothing needs privilege.

### Files and directories

- **Data files** are opened `O_RDWR | O_CLOEXEC | O_NOFOLLOW` (read-only: `O_RDONLY | O_CLOEXEC | O_NOFOLLOW`) with `openat` relative to the store directory's descriptor; the name is a single validated path component. Anything but a regular file is refused. `F_NOCACHE` and `F_RDAHEAD 0` are set on each: a hint only (requests aligned to the kernel page, 16 KiB on Apple silicon, bypass the cache), never part of a durability argument. macOS has no direct I/O.
- **New files** are created `O_CREAT | O_EXCL`, mode 0600; **directories** mode 0700, then the parent (the directory's `..`) is flushed on its own volume, also when the directory already exists (an earlier attempt may have died before the flush). Where the caller may not open the parent, the directory itself is flushed, which commits the volume's transaction (APFS) or journal (HFS+) holding its entry. A directory the call made is removed again if its open or flush fails, when it is still the one made (same device and inode). For an existing directory, a read-only volume or one that cannot flush a directory (and has not accepted `F_FULLFSYNC`) is not an error.
- **Rename** is `renameat`; a rename that must not replace is `renameatx_np(RENAME_EXCL)`.

### The I/O queue

One tier, synchronous: every data operation is one system call (`pwrite`, `pread`, or the flush). A queue for one operation at a time performs it inline in `submit`; a parallel queue (a `Submitter`'s, the blocking API's parallel lanes) runs on the submit pool's worker threads, started on first use and parked while idle. POSIX AIO is not used (small limits, and its `aio_fsync` never reaches the drive). One call transfers at most `INT_MAX` bytes; a longer buffer transfers short. `StoreReport::io` names the path. An idle store makes no system calls and has no timers: none of its threads runs on a CPU, and it moves no byte to or from storage (checked in CI).

### Flushes and the flush check

Every flush is `F_FULLFSYNC`: macOS has no data-only drive flush, and `fsync` never reaches the drive's cache. A `PosixPlatform` (with its clones) keeps one flush state for each volume (by device number and mount source), shared by every directory and file opened through it. The simple API makes a new platform for each create or open, so each one starts from "not asked". The state has three values:

- **Not asked.** Every writable create or open checks, unless the volume has refused: one `F_FULLFSYNC` of the container, then one of its directory (a few milliseconds). The first answer is recorded.
- **Accepted.** Every flush is `F_FULLFSYNC`. A later refusal (another vnode, a race, a later open's check) is a failed flush, never a downgrade, because the store's class rests on the acceptance.
- **Refused** (`ENOTSUP`, `EOPNOTSUPP`, `ENOSYS`, `ENOTTY`, `EINVAL`), recorded only from "not asked". The store is `Unsafe` (`FullFlushUnsupported`) and refused unless overridden; an overridden store's flushes are all `fsync` from then on, directory flushes included, so it never meets the refusal again. Every receipt is labelled with the override.

A read-only open makes no flush check. Its report shows its platform's state for the volume: Yes, No, or Unknown when no writer on the same platform has asked. Through the simple API it is Unknown (`FullFlushUnsupported`, so Unverified); a read-only open is never refused for its class.

### Ownership lock

`fcntl(F_OFD_SETLK)` over the whole file on a `dup` of the I/O descriptor (macOS 14 and later); before macOS 14, where OFD locks are private API, `flock(LOCK_NB)`, which has the same ownership. The kind is chosen by OS release (`kern.osproductversion`; an unreadable release takes OFD), never by probing the call, and the two are never mixed on one file. Writers take the exclusive form, read-only opens the shared one. The kernel releases a killed owner's lock (tested).

### Space

- **Allocation** is `F_PREALLOCATE` (`F_ALLOCATEALL`, contiguous first, then not) of the growth past the blocks the file holds, then `ftruncate` to the new size: real blocks, read as zeros. It never truncates.
- **Allocating inside a file** is not available (`F_PREALLOCATE` only extends): `ENOTSUP`. The engine writes a capped region's slack, and the rest of a growth's extent, instead. An empty range is a no-op and a range past the end `EINVAL`, as the contract asks.
- **Release** is `F_PUNCHHOLE`; the range must be aligned to the file system's block. Trim in place is unsupported (`EOPNOTSUPP`).
- **Range state** reads nothing: unwritten and shared are `Unknown` (no unprivileged extent map), and page-cache residency is not reported (writes not aligned to the kernel page, 16 KiB on Apple silicon, stay cached by design, so it would decide nothing).

### The probe

| Fact | Source |
|---|---|
| File system, local, removable mount | `fstatfs`: `f_fstypename`, `MNT_LOCAL`, `MNT_REMOVABLE`; `f_mntfromname` names the disk |
| Release; hypervisor | `kern.osproductversion`; `kern.hv_vmm_present` |
| Machine architecture | `hw.optional.arm64` (decides the allowlist below, whatever the build: Rosetta) |
| Device: internal, protocol, model, removable and ejectable media, registry path | DiskArbitration's description of the BSD disk (a `/dev/disk…` mount source only) |
| Thunderbolt tunnel; RAID or multi-store container | IOKit from the volume's own media entry: `IOPCITunnelled` searched over every ancestor; every entry up to the root must have one parent. The media's `BSD Name` must read back first, so a refused read never passes for an absent property |
| Full and directory flush | The flush check (above) |

**Classes.** Never power-safe on macOS (no power-loss-protection claim from Apple; `F_FULLFSYNC` is best effort; APFS is copy-on-write). **FlushRequired** for APFS on an internal device whose `F_FULLFSYNC` was accepted, and nothing else. **Unverified** for HFS+ and any other local file system (unqualified), any device not known to be internal (`DeviceNotInternal`), under a hypervisor, and a read-only open whose flush state is unknown. **Unsafe** where `F_FULLFSYNC` is refused, and on FAT, exFAT, FUSE and network volumes.

**Internal** is an allowlist. Every one of these must hold:

- DiskArbitration calls the device internal.
- Its media is known to be neither removable nor ejectable, and the mount is not removable.
- Its protocol is `Apple Fabric`. On an Intel Mac, `PCI-Express` and `SATA` count as well.
- It is neither a disk image (a virtual-disk layer is reported) nor a virtual machine's disk.
- IOKit shows its media on a single line of parents, with nothing on that line tunnelled over Thunderbolt.
- Its registry path names no Thunderbolt or USB controller.

A device that fails a rule is `No`; one where a fact cannot be read is `Unknown`. Both are Unverified.

### Known limitations

- **Not yet seen on Apple's own storage stack.** CI's macOS runners are virtual machines. Their APFS volume's description has no protocol, so the runner is Unverified (and under a hypervisor anyway). Whether a real internal APFS volume reads as internal (Apple silicon, Intel T2) is checked on real hardware next. If not, the cost is availability: the store is Unverified, and an attestation opens it.
- **Apple silicon's Thunderbolt tunnels** are not known to carry `IOPCITunnelled`, so on Apple silicon only `Apple Fabric` counts as internal. A Mac Pro's PCIe card is Unverified there.
- **A multi-store APFS container** built by hand with an internal main store and an external secondary store is caught only if APFS shows the container under every store. If APFS shows it under the main store alone, the store reads as internal and is classed flush-required: the unsafe direction, in a deliberate and unusual setup. AppleRAID and CoreStorage sets are caught.
- **Intel edge cases IOKit cannot tell apart**, classed flush-required if they occur: hot-plug SATA or PCIe that is not Thunderbolt (ExpressCard eSATA, a Mac Pro's eSATA card) whose driver reports it internal and fixed, and a Thunderbolt enclosure reporting itself internal behind a sandbox that filters IOKit property reads by name.
- **Internal is not a correct flush.** A replaced or third-party internal SSD passes the allowlist; its `F_FULLFSYNC` behaviour is its own.
- **No direct I/O, no in-file allocation, no extent map, no trim in place.** See above.
- **Cost.** A writable create or open makes two `F_FULLFSYNC`s for the flush check, and creating a directory one more for its parent.
- An open interrupted by `EINTR` is retried up to 64 times and counted.

Mutation testing of the macOS backend runs on CI's macOS runners (`mutate.py --only-platform`); the Linux shards skip it.

Source: [`crates/store-io-posix/src/mac/`](../crates/store-io-posix/src/mac/) (`platform.rs`, `file.rs`, `dir.rs`, `lock.rs`, `alloc.rs`, `probe.rs`, `sys.rs`), [`crates/store-io-posix/src/posix.rs`](../crates/store-io-posix/src/posix.rs), [`crates/store-io-core/src/decide.rs`](../crates/store-io-core/src/decide.rs)

---

## 6. The simulator

`store-io-sim` implements the same platform interface as the native backends, entirely in memory, so the whole engine runs on it deterministically: the same seed and the same calls give the same run, byte for byte, which a trace hash checks.

**What it models**

- One device or several, each file placed on one, with a volatile write cache or power-safe; a crash can take one device or all. Every file has *visible* bytes (what reads return) and *media* bytes (what survives a crash), and a visible and a durable length.
- Operations take effect when they complete, not when they are submitted; with reordering on, completions arrive in a seeded random order.
- A completed write updates the visible bytes. On a power-safe device, or with `dsync` (modelled as FUA), it updates the media at completion; otherwise it waits in the volatile cache.
- A data flush persists exactly the flushed file's cached writes that completed *before the flush was submitted*, and makes the file's length durable. A full flush persists every cached write of its file. A setting (`share_flushes`) makes a flush carry the writes of every file on the device.
- Blocks two files share after a clone, holes, and NTFS's valid data length.
- Directory entries (create, rename, delete) are visible at once and durable only after a directory sync. A created directory is durable at once.
- Direct-I/O rules: a transfer whose offset or length is not a multiple of the logical block, or whose buffer is not 4096-aligned, completes with `EINVAL` and never reaches the device.
- A **crash** keeps every cached write, none, a chosen subset (a bit mask over up to 64 cached writes), a seeded random choice that may also tear a write at a logical-block boundary, or each cached write's exact fate (kept, lost, or torn after so many blocks, for any number of writes: what a crash enumeration gives); then it truncates every file to its durable length (past what reached the media, unwritten), restores every directory to its durable entries, releases every lock and invalidates every handle.
- **Crash points**: a step probe runs before every step that can change what a crash leaves (each operation a queue accepts, and each create, rename, unlink, directory sync, allocation, length change, release and full flush). It can cut the power there: that step and every later one fail with `EIO`, operations in flight complete with `EIO` unapplied, until the crash. A journaling file system's metadata commit (every name and file length durable, the data as cached) can be applied before a crash; a process can die with the machine up (its locks released, its handles dead, its cache kept for the next flush).
- **Faults**, targeted ("the third flush fails") or at a per-million rate from the seed: write or flush errors; a failed flush that keeps the cache, or drops it so the next flush succeeds with nothing to write (the Linux `fsync` failure behaviour); flushes that lie; short writes and reads; lost writes; misdirected writes; a failed directory sync; unreadable ranges; running out of space; and pages in the OS page cache.
- The probe returns evidence derived from the device kind (a simulated NVMe device on a qualified file system), or whatever evidence the test supplies.

**What it does not model**: tears smaller than a logical block; timing and latency; file-system behaviour beyond the items above. It shows that the engine's logic is right against a precise device model; whether real devices follow that model is what the real-device tests and the planned power-cut rig are for ([Durability](./DURABILITY.md), section 13).

Source: [`crates/store-io-sim/src/world.rs`](../crates/store-io-sim/src/world.rs), [`crates/store-io-sim/src/fault.rs`](../crates/store-io-sim/src/fault.rs), [`crates/store-io-sim/src/platform.rs`](../crates/store-io-sim/src/platform.rs), [`crates/store-io-sim/tests/model.rs`](../crates/store-io-sim/tests/model.rs)

---

<div align="center"><sub>Apache-2.0 OR MIT &middot; &copy; 2026 James Gober</sub></div>
