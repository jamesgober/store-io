//! Gathers [`Evidence`] about a file: filesystem, mount, inode, stack,
//! device and hypervisor. Fills facts in; never decides a class, never writes
//! a file (the direct-I/O canary is the engine's job through `range_state`).
//!
//! Every value read from sysfs, procfs or a device is bounds-checked and
//! treated as hostile: a missing or unparsable source leaves the fact
//! unknown and lists it in `missing`.

pub(crate) mod block;
pub(crate) mod fs;
pub(crate) mod health;
pub(crate) mod identity;
pub(crate) mod members;
pub(crate) mod virt;

use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use store_io_core::class::Missing;
use store_io_core::evidence::{Evidence, FsKind, PlatformKind, Tri};
use store_io_platform::RawResult;

use crate::dir::PosixDir;
use crate::file::PosixFile;
use crate::sys;

/// Largest `/proc/self/mountinfo` the probe will read.
const MOUNTINFO_MAX: usize = 8 << 20;

/// Probes `file`, using `dir` only to locate the mount in `mountinfo`.
pub(crate) fn probe(dir: &PosixDir, file: &PosixFile) -> RawResult<Evidence> {
    let fd = file.raw();
    // If even fstat fails nothing can be learned: report the raw error.
    let st = sys::fstat(fd)?;
    let mut ev = Evidence::unknown(PlatformKind::Linux);

    let release = sys::kernel_release();
    ev.kernel = release.as_deref().and_then(virt::kernel_version);
    ev.hypervisor = virt::detect(release.as_deref());

    let sx = sys::statx(fd, sys::STATX_PROBE_MASK).ok();
    let bdev = file.is_block_device();
    let dev = device_number(&st, sx.as_ref(), bdev);
    let mut others = Vec::new();

    if bdev {
        ev.fs.kind = FsKind::Raw;
        ev.fs.cow = Tri::No;
        ev.fs.full_flush = Tri::Yes;
        ev.fs.dir_flush = Tri::Yes;
    } else {
        others = filesystem(dir, fd, dev, sx.as_ref(), &mut ev);
    }

    match sx {
        Some(sx) => {
            let d = fs::dio_facts(&sx);
            if d.reported {
                ev.fs.dio_mem_align = d.mem_align;
                ev.fs.dio_offset_align = d.offset_align;
                if d.offset_align == 0 {
                    // The filesystem says direct I/O on this file would be
                    // served through the page cache (ext4 +j, verity, inline).
                    ev.fs.direct_io = Tri::No;
                }
            } else {
                ev.missing.insert(Missing::DioAlignment);
            }
            if d.atomic_reported {
                ev.fs.os_atomic_unit = d.atomic_unit;
            }
            if d.transformed {
                ev.fs.transformed = true;
            }
        }
        None => ev.missing.insert(Missing::DioAlignment),
    }

    stack_and_device(dev, &others, block::walk, &mut ev);
    ev.device.identity = identity::of(
        dev,
        identity::Context {
            hosted: ev.hypervisor.is_some(),
            single_device: single_device_fs(fd, dev, bdev),
        },
    );
    if ev.fs.kind == FsKind::Btrfs {
        ev.device.members = identity::btrfs_members(fd, ev.hypervisor.is_some());
    }

    let len = u64::try_from(st.st_size).unwrap_or(0).max(1);
    if sys::cachestat(fd, 0, len).is_err() {
        ev.missing.insert(Missing::PageCache);
    }
    Ok(ev)
}

/// The walks from every device `file`'s data or its file system's journal
/// lies on, as [`probe`] judges them.
fn walks_under(dir: &PosixDir, file: &PosixFile) -> RawResult<Vec<Option<block::StackWalk>>> {
    let fd = file.raw();
    let st = sys::fstat(fd)?;
    let sx = sys::statx(fd, sys::STATX_PROBE_MASK).ok();
    let bdev = file.is_block_device();
    let dev = device_number(&st, sx.as_ref(), bdev);
    let mut devices = vec![Some(dev).filter(|d| d.0 != 0)];
    if !bdev {
        let mut not_kept = Evidence::unknown(PlatformKind::Linux);
        devices.extend(filesystem(dir, fd, dev, sx.as_ref(), &mut not_kept));
    }
    Ok(devices
        .into_iter()
        .map(|d| d.and_then(|(major, minor)| block::walk(major, minor)))
        .collect())
}

/// The physical devices `file` lives on (the probe's identity part alone:
/// `fstat`, `fstatfs`, sysfs and `mountinfo` reads, no flush).
pub(crate) fn device_identity(file: &PosixFile) -> store_io_core::identity::DeviceIdentity {
    let Ok(st) = sys::fstat(file.raw()) else {
        return store_io_core::identity::DeviceIdentity::unknown();
    };
    let sx = sys::statx(file.raw(), sys::STATX_PROBE_MASK).ok();
    let bdev = file.is_block_device();
    let dev = device_number(&st, sx.as_ref(), bdev);
    identity::of(
        dev,
        identity::Context {
            hosted: hosted(),
            single_device: single_device_fs(file.raw(), dev, bdev),
        },
    )
}

/// Whether a hypervisor hosts this machine, read once per process: it
/// cannot change while the process runs, and reading it (DMI, the
/// hypervisor node, `/proc/cpuinfo`) costs hundreds of microseconds, on a
/// ditto's path. The device walk itself is read every time.
fn hosted() -> bool {
    static HOSTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HOSTED.get_or_init(|| virt::detect(sys::kernel_release().as_deref()).is_some())
}

/// Whether the file's data lives only on the device `dev` names: a raw
/// block device, ext4 with its journal inside (`/proc/fs/jbd2`: ext4's
/// mount options never show an external journal), or XFS with no log or
/// realtime device elsewhere (its mount's super options). Any other file
/// system may keep data on other devices (or none), so the identity is
/// incomplete there.
fn single_device_fs(fd: std::os::fd::RawFd, dev: (u32, u32), bdev: bool) -> bool {
    if bdev {
        return true;
    }
    let Some(magic) = sys::fstatfs(fd)
        .ok()
        .map(|s| (s.f_type as u64) & 0xFFFF_FFFF)
    else {
        return false;
    };
    let options = || {
        block::read_bounded(Path::new("/proc/self/mountinfo"), MOUNTINFO_MAX)
            .and_then(|text| fs::find_mount(&text, None, Some(dev), None))
            .map(|e| e.super_options)
    };
    let ext4_internal = || {
        let uevent = Path::new(&format!("/sys/dev/block/{}:{}", dev.0, dev.1)).join("uevent");
        block::read_sysfs(&uevent)
            .and_then(|u| fs::uevent_devname(&u))
            .is_some_and(|n| journal_inside(&n))
    };
    identity::fs_counts(fs::fs_kind(magic, None), options, ext4_internal)
}

/// Whether jbd2 runs a journal inside the ext4 on `devname`.
fn journal_inside(devname: &str) -> bool {
    let entries: Vec<String> = std::fs::read_dir("/proc/fs/jbd2")
        .map(|rd| {
            rd.take(4096)
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    identity::jbd2_internal(&entries, devname)
}

/// The device the file lives on: for a block device its own number, else
/// the filesystem's. statx is preferred; `st_dev` is decoded otherwise.
fn device_number(st: &libc::stat, sx: Option<&sys::Statx>, bdev: bool) -> (u32, u32) {
    match sx {
        Some(sx) if bdev => (sx.stx_rdev_major, sx.stx_rdev_minor),
        Some(sx) => (sx.stx_dev_major, sx.stx_dev_minor),
        None if bdev => split_dev(st.st_rdev),
        None => split_dev(st.st_dev),
    }
}

/// Splits a glibc `dev_t` into `(major, minor)`.
pub(crate) fn split_dev(dev: u64) -> (u32, u32) {
    let major = ((dev >> 32) & 0xFFFF_F000) | ((dev >> 8) & 0xFFF);
    let minor = ((dev >> 12) & 0xFFFF_FF00) | (dev & 0xFF);
    (major as u32, minor as u32)
}

/// Filesystem kind, mount options, ext4 effective options and inode flags;
/// returns the other devices the file system uses ([`other_devices`]).
fn filesystem(
    dir: &PosixDir,
    fd: std::os::fd::RawFd,
    dev: (u32, u32),
    sx: Option<&sys::Statx>,
    ev: &mut Evidence,
) -> Vec<Option<(u32, u32)>> {
    let magic = sys::fstatfs(fd)
        .ok()
        .map(|s| (s.f_type as u64) & 0xFFFF_FFFF);
    let mnt_id = sx
        .filter(|s| s.stx_mask & libc::STATX_MNT_ID != 0)
        .map(|s| s.stx_mnt_id);
    let dir_path = std::fs::read_link(format!("/proc/self/fd/{}", dir.raw()))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let entry = block::read_bounded(Path::new("/proc/self/mountinfo"), MOUNTINFO_MAX)
        .and_then(|text| fs::find_mount(&text, mnt_id, Some(dev), dir_path.as_deref()));

    let kind = fs::fs_kind(
        magic.unwrap_or(0),
        entry.as_ref().map(|e| e.fstype.as_str()),
    );
    ev.fs.kind = kind;

    let mut m = match &entry {
        Some(e) => fs::mount_facts(&e.fstype, &e.options, &e.super_options),
        None => fs::MountFacts::default(),
    };
    let mut effective = false;
    let mut internal = false;
    if kind == FsKind::Ext4 {
        let devname = block::read_sysfs(
            &Path::new(&format!("/sys/dev/block/{}:{}", dev.0, dev.1)).join("uevent"),
        )
        .and_then(|u| fs::uevent_devname(&u))
        .or_else(|| {
            entry
                .as_ref()
                .and_then(|e| fs::basename(&e.source).map(str::to_owned))
        });
        internal = devname.as_deref().is_some_and(journal_inside);
        if let Some(text) = devname.and_then(|n| {
            block::read_bounded(Path::new(&format!("/proc/fs/ext4/{n}/options")), 1 << 16)
        }) {
            m.merge(&fs::ext4_options_facts(&text));
            // Without a journal its metadata has no order at a crash.
            m.weak_error_mode |= !m.journaled;
            effective = true;
        }
    }
    if !options_known(kind, entry.is_some(), effective) {
        ev.missing.insert(Missing::MountOptions);
    }

    let inode = match sys::inode_flags(fd) {
        Ok(flags) => fs::inode_facts(flags),
        Err(_) => {
            ev.missing.insert(Missing::InodeFlags);
            fs::InodeFacts::default()
        }
    };

    ev.fs.data_journal = m.data_journal || inode.data_journal;
    ev.fs.no_barrier = m.no_barrier;
    ev.fs.weak_error_mode = m.weak_error_mode;
    ev.fs.sync_disabled = m.sync_disabled;
    ev.fs.transformed = m.compressed || inode.transformed;
    ev.fs.cow = match kind {
        FsKind::Btrfs | FsKind::Zfs | FsKind::Bcachefs => Tri::Yes,
        FsKind::Ext4 | FsKind::Xfs | FsKind::F2fs | FsKind::Fat | FsKind::Tmpfs | FsKind::Ntfs3 => {
            Tri::No
        }
        _ => Tri::Unknown,
    };
    let local = matches!(
        kind,
        FsKind::Ext4
            | FsKind::Xfs
            | FsKind::Btrfs
            | FsKind::Zfs
            | FsKind::Bcachefs
            | FsKind::F2fs
            | FsKind::Ntfs3
            | FsKind::Tmpfs
            | FsKind::Fat
    );
    if local {
        ev.fs.full_flush = Tri::Yes;
        ev.fs.dir_flush = Tri::Yes;
    }
    let super_options = entry.as_ref().map_or("", |e| &e.super_options);
    other_devices(kind, m.journaled, internal, super_options)
}

/// Whether every mount option that weakens durability would have been seen,
/// `mounted` telling whether `mountinfo` has the mount and `effective`
/// whether ext4's own list was read. That list holds every option in force,
/// the superblock's defaults included, which `mountinfo` leaves out: an ext4
/// mount needs it, and needs nothing else.
fn options_known(kind: FsKind, mounted: bool, effective: bool) -> bool {
    if kind == FsKind::Ext4 {
        effective
    } else {
        mounted
    }
}

/// No disk was found under the store: every device fact is missing.
fn nothing_read(ev: &mut Evidence) {
    for m in [
        Missing::Stack,
        Missing::OsCacheMode,
        Missing::Identify,
        Missing::Smart,
        Missing::CachePresence,
        Missing::CacheEnabled,
        Missing::AtomicFields,
    ] {
        ev.missing.insert(m);
    }
}

/// The devices a file system uses besides the one it is mounted from, `None`
/// for one that cannot be found: ext4's external journal (`journaled`: its
/// options name a data mode, which they do only with a journal; `internal`:
/// jbd2 has one inside), or what an XFS mount's `super_options` name.
fn other_devices(
    kind: FsKind,
    journaled: bool,
    internal: bool,
    super_options: &str,
) -> Vec<Option<(u32, u32)>> {
    match kind {
        FsKind::Ext4 if journaled && !internal => vec![None],
        FsKind::Xfs => identity::xfs_other_devices(super_options)
            .map(|path| {
                let m = std::fs::metadata(fs::unescape(path)).ok()?;
                m.file_type().is_block_device().then(|| split_dev(m.rdev()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The sysfs stack walk from the store's device and from each `other` one
/// its file system uses, judged as one ([`judge`]).
fn stack_and_device(
    dev: (u32, u32),
    others: &[Option<(u32, u32)>],
    walk: impl Fn(u32, u32) -> Option<block::StackWalk>,
    ev: &mut Evidence,
) {
    // Major 0 is an anonymous device: btrfs, overlay, network or FUSE. No
    // block node to walk from (btrfs's own device list is not read yet).
    let Some(w) = Some(dev).filter(|d| d.0 != 0).and_then(|d| walk(d.0, d.1)) else {
        nothing_read(ev);
        return;
    };
    let mut walks = vec![Some(w)];
    walks.extend(others.iter().map(|o| o.and_then(|d| walk(d.0, d.1))));
    judge(walks, ev);
}

/// Every leaf's queue attributes and NVMe Identify, joined: each holds part
/// of the store, so the weakest decides ([`members::weakest`]). `None` is a
/// device that was not found.
fn judge(walks: Vec<Option<block::StackWalk>>, ev: &mut Evidence) {
    let mut all = Vec::new();
    for w in walks {
        let Some(w) = w else {
            all.push(members::Member::unseen());
            continue;
        };
        for l in &w.layers {
            if !ev.stack.contains(l) {
                ev.stack.push(*l);
            }
        }
        if w.uncertain || w.level_unknown {
            ev.missing.insert(Missing::Stack);
        }
        if w.unseen {
            all.push(members::Member::unseen());
        }
        all.extend(w.leaves.iter().map(|l| {
            let leaf = block::leaf_facts(&l.node);
            let nv = block::nvme_facts(&leaf);
            members::Member::new(&leaf, l.above, w.top(), nv)
        }));
    }
    let Some(m) = members::weakest(all) else {
        nothing_read(ev);
        return;
    };
    ev.device = m.device;
    ev.privilege = m.privilege;
    ev.missing = ev.missing.union(m.missing);
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use store_io_core::class::DurabilityClass;
    use store_io_core::decide::{Trust, decide};
    use store_io_core::evidence::{OsCacheMode, StackLayer};

    use super::block::tests::{link, sysfs};
    use super::*;

    #[test]
    fn test_mount_options_are_known_only_where_all_would_show() {
        for mounted in [false, true] {
            assert!(options_known(FsKind::Ext4, mounted, true));
            assert!(!options_known(FsKind::Ext4, mounted, false));
            assert_eq!(options_known(FsKind::Xfs, mounted, false), mounted);
        }
    }

    /// The class of an ext4 store over what the walks reached.
    fn class_of(walks: Vec<Option<block::StackWalk>>) -> (Evidence, DurabilityClass) {
        let mut ev = Evidence::unknown(PlatformKind::Linux);
        ev.fs.kind = FsKind::Ext4;
        ev.fs.cow = Tri::No;
        judge(walks, &mut ev);
        let class = decide(&ev, &Trust::default()).class;
        (ev, class)
    }

    /// From a sysfs tree to the class: every member counts, on every path,
    /// and so does a device of the file system's that was not found.
    #[test]
    fn test_every_disk_under_the_store_is_judged() {
        let root = sysfs(
            "judge",
            &[
                ("md0/md/level", "raid1"),
                ("md0/queue/write_cache", "write back"),
                ("md1/md/level", "raid1"),
                ("md1/queue/write_cache", "write back"),
                ("md2/md/level", "raid1"),
                ("md2/queue/write_cache", "write back"),
                ("dm-0/dm/uuid", "LVM-a"),
                ("dm-0/queue/write_cache", "write through"),
                ("sda/queue/write_cache", "write back"),
                ("sdb/queue/write_cache", "write through"),
                ("sdc/queue/write_cache", "write back"),
            ],
        );
        for (from, to) in [
            ("md0/slaves/sda", "sda"),
            ("md0/slaves/sdb", "sdb"),
            ("md1/slaves/sda", "sda"),
            ("md1/slaves/sdc", "sdc"),
            ("dm-0/slaves/sda", "sda"),
        ] {
            link(&root, from, to);
        }
        let walk = |n: &str| Some(block::walk_at(root.join(n)));
        let flush = DurabilityClass::FlushRequired;
        let unverified = DurabilityClass::Unverified;
        assert_eq!(class_of(vec![walk("sda")]).1, flush);
        assert_eq!(class_of(vec![walk("md1")]).1, flush);
        let (ev, class) = class_of(vec![walk("md0")]);
        assert_eq!(class, unverified, "its second disk gets no flush");
        assert_eq!(ev.device.os_cache_mode, OsCacheMode::WriteThrough);
        assert_eq!(ev.stack, [StackLayer::Mirror]);
        assert_eq!(class_of(vec![walk("dm-0")]).1, unverified, "dropped above");
        // A log or realtime device: judged, or not found.
        assert_eq!(class_of(vec![walk("sda"), walk("sdc")]).1, flush);
        assert_eq!(class_of(vec![walk("sda"), walk("sdb")]).1, unverified);
        let (ev, class) = class_of(vec![walk("sda"), None]);
        assert_eq!(class, unverified);
        assert!(ev.missing.contains(Missing::Stack));
        // A member the walk could not follow.
        link(&root, "md2/slaves/sda", "sda");
        link(&root, "md2/slaves/sdx", "gone");
        let (ev, class) = class_of(vec![walk("md2")]);
        assert_eq!(class, unverified);
        assert!(ev.missing.contains(Missing::Stack));
        // The probe walks the other devices too.
        let by_minor = |major, minor| match (major, minor) {
            (8, 0) => walk("sda"),
            (8, 16) => walk("sdb"),
            (8, 32) => walk("sdc"),
            _ => None,
        };
        for (dev, others, want) in [
            ((8, 0), vec![], OsCacheMode::WriteBack),
            ((8, 0), vec![Some((8, 32))], OsCacheMode::WriteBack),
            ((8, 0), vec![Some((8, 16))], OsCacheMode::WriteThrough),
            ((8, 0), vec![Some((8, 99))], OsCacheMode::Unknown),
            ((8, 0), vec![None], OsCacheMode::Unknown),
            ((0, 0), vec![Some((8, 0))], OsCacheMode::Unknown),
        ] {
            let mut ev = Evidence::unknown(PlatformKind::Linux);
            stack_and_device(dev, &others, by_minor, &mut ev);
            assert_eq!(ev.device.os_cache_mode, want, "{dev:?} {others:?}");
        }
        // A layer of unknown kind is named, and flushed where flushes pass.
        std::fs::write(root.join("md1/md/level"), "raid9").unwrap();
        let (ev, class) = class_of(vec![walk("md1")]);
        assert_eq!(class, flush);
        assert!(ev.missing.contains(Missing::Stack));
        // LVM RAID: its level is not known, and says so.
        std::fs::create_dir_all(root.join("dm-1/dm")).unwrap();
        std::fs::write(root.join("dm-1/dm/uuid"), "LVM-a").unwrap();
        std::fs::write(root.join("dm-1/dm/name"), "vg-r_rimage_0").unwrap();
        link(&root, "dm-1/slaves/sda", "sda");
        let (ev, class) = class_of(vec![walk("dm-1")]);
        assert_eq!(class, unverified, "a mode above that was not read");
        assert!(ev.missing.contains(Missing::OsCacheMode));
        assert!(ev.missing.contains(Missing::Stack));
        let _gone = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_a_file_system_names_its_other_devices() {
        let of = other_devices;
        assert_eq!(of(FsKind::Ext4, true, true, ""), []);
        assert_eq!(of(FsKind::Ext4, false, false, ""), [], "no journal at all");
        assert_eq!(of(FsKind::Ext4, true, false, ""), [None], "one elsewhere");
        assert_eq!(of(FsKind::Xfs, false, false, "rw,noquota"), []);
        assert_eq!(
            of(FsKind::Xfs, false, false, "rw,logdev=/dev/null,rtdev=/none"),
            [None, None],
            "not a block device, and not there"
        );
        assert_eq!(of(FsKind::Btrfs, true, false, "logdev=/none"), []);
    }

    #[test]
    fn test_split_dev_decodes_glibc_layout() {
        assert_eq!(split_dev(0x0830), (8, 48));
        // makedev(259, 3): major 0x103 in bits 8..20, minor 3 in bits 0..8.
        assert_eq!(split_dev(0x1_0303), (259, 3));
        assert_eq!(split_dev(0), (0, 0));
        // High bits: major 0x12345, minor 0xABCDEF
        let dev = ((0x1_2000u64) << 32) | (0x345u64 << 8) | ((0xAB_CD00u64) << 12) | 0xEF;
        assert_eq!(split_dev(dev), (0x1_2345, 0xAB_CDEF));
    }
}
