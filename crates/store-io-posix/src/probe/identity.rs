//! Device identity on Linux (PLANNING R5.2): every whole disk under the
//! file system, with the identifiers sysfs reports for it, readable without
//! privilege.
//!
//! An identity is complete only when every leaf is a disk the probe can see
//! whole: a local NVMe disk with its controller's serial or subsystem name,
//! a USB disk with its bridge named, or a SATA disk; and only on bare metal,
//! on ext4 with its journal inside, XFS with no log or realtime device
//! elsewhere, or a raw block device; and with no member hidden from the
//! walk (bcache's cache device is never listed as a slave). A SCSI
//! or SAS disk may be a hardware RAID's logical drive (two of them can share
//! one array), a disk of unknown bus may be a ZFS volume or a
//! persistent-memory namespace sharing a pool, memory devices share the
//! machine's memory, a cloud volume (EBS, a persistent disk) is a remote
//! target behind a local NVMe controller, a loop device is a file on a
//! file system the walk does not judge, a virtual machine's disks may share
//! a host disk, and other file systems may keep data on other devices: all
//! of those are incomplete, never distinct.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use store_io_core::evidence::{Bus, FsKind};
use store_io_core::identity::{DeviceId, DeviceIdentity, DeviceNode};

use super::block::{self, read_sysfs};
use super::split_dev;

/// How many loop devices deep a backing file is followed.
const LOOP_DEPTH: usize = 4;

/// What decides completeness beyond the walk itself.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Context {
    /// A hypervisor was detected: the disks may be files on a host disk.
    pub hosted: bool,
    /// The file system keeps the file's data on the device `st_dev` names
    /// (ext4, XFS without a log or realtime device elsewhere, or a raw
    /// block device).
    pub single_device: bool,
}

/// The identity of the device numbered `dev` (a file system's `st_dev`, or a
/// block device's own number). Anonymous devices (major 0: btrfs, overlay,
/// network and FUSE file systems, tmpfs) are unknown.
pub(crate) fn of(dev: (u32, u32), cx: Context) -> DeviceIdentity {
    let mut id = DeviceIdentity {
        devices: Vec::new(),
        complete: cx.single_device,
    };
    let _named_all = add(&mut id, dev, cx.hosted, 0);
    if id.devices.is_empty() {
        id.complete = false;
    }
    id
}

/// Whether a leaf counts toward a complete identity: an NVMe disk with its
/// controller named and a USB disk with its bridge named (`named`: the
/// namespaces of one controller, the LUNs behind one bridge, are one
/// device), and a SATA disk, on bare metal only; nothing else (SCSI and SAS
/// may be a RAID's logical drives, an unknown bus may be a pooled volume,
/// memory devices share the machine's memory, a virtual or remote disk
/// hides its device).
pub(crate) fn leaf_counts(bus: Bus, hosted: bool, named: bool) -> bool {
    match bus {
        Bus::Nvme | Bus::Usb => !hosted && named,
        Bus::Sata => !hosted,
        _ => false,
    }
}

/// The USB bridge a disk hangs from, as the sysfs path of its USB device
/// (everything before the SCSI host the bridge presents): the LUNs of one
/// enclosure or dock share it.
pub(crate) fn usb_bridge(device_path: &str) -> Option<String> {
    let at = device_path.find("/host")?;
    let bridge = &device_path[..at];
    bridge
        .contains("/usb")
        .then(|| format!("usb-bridge:{bridge}"))
}

/// Whether ext4 keeps its journal inside the file system: jbd2 names an
/// internal journal `<device>-<inode>` and an external one by the journal
/// device's own name, so only the first form is on the store's device (an
/// ext4 without a journal has no entry: not counted either).
pub(crate) fn jbd2_internal(entries: &[String], devname: &str) -> bool {
    entries.iter().any(|e| {
        e.strip_prefix(devname)
            .and_then(|r| r.strip_prefix('-'))
            .is_some_and(|ino| !ino.is_empty() && ino.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Whether an NVMe model names a cloud volume (a remote target behind a
/// local controller, even on a bare-metal instance).
pub(crate) fn cloud_volume(model: Option<&str>) -> bool {
    model.is_some_and(|m| {
        let m = m.to_ascii_lowercase();
        m.contains("amazon elastic block store") || m.contains("nvme_card-pd")
    })
}

/// Whether a file system's data stays on the one device `st_dev` names:
/// ext4 with its journal inside (`ext4_internal`, read only for ext4: its
/// mount options never show an external journal), or XFS whose mount
/// (`xfs_options`, read only for XFS) has no log or realtime device
/// elsewhere.
pub(crate) fn fs_counts(
    kind: FsKind,
    xfs_options: impl FnOnce() -> Option<String>,
    ext4_internal: impl FnOnce() -> bool,
) -> bool {
    match kind {
        FsKind::Ext4 => ext4_internal(),
        FsKind::Xfs => xfs_options().is_some_and(|o| !xfs_uses_other_devices(&o)),
        _ => false,
    }
}

/// Whether an XFS mount keeps part of the file system on another device
/// (`logdev=`, `rtdev=` in its super options).
pub(crate) fn xfs_uses_other_devices(super_options: &str) -> bool {
    xfs_other_devices(super_options).next().is_some()
}

/// The devices an XFS mount names in its super options besides its own
/// (`logdev=`, `rtdev=`).
pub(crate) fn xfs_other_devices(super_options: &str) -> impl Iterator<Item = &str> {
    super_options.split(',').filter_map(|o| {
        o.strip_prefix("logdev=")
            .or_else(|| o.strip_prefix("rtdev="))
    })
}

/// Adds the disks under `dev` to `id`. Whether every one of them was
/// reached and named (a weaker claim than `complete`, which also asks that
/// each name be one no other disk can have).
fn add(id: &mut DeviceIdentity, dev: (u32, u32), hosted: bool, depth: usize) -> bool {
    if dev.0 == 0 || depth > LOOP_DEPTH {
        id.complete = false;
        return false;
    }
    let Some(walk) = block::walk(dev.0, dev.1) else {
        id.complete = false;
        return false;
    };
    add_walk(id, &walk, hosted, depth)
}

/// The leaves `walk` reached, added to `id` (a loop device's backing
/// device followed, `depth` loops deep so far). As [`add`].
fn add_walk(id: &mut DeviceIdentity, walk: &block::StackWalk, hosted: bool, depth: usize) -> bool {
    let mut all = !(walk.unseen || walk.hidden_members);
    if walk.uncertain || walk.unseen || walk.hidden_members || walk.leaves.is_empty() {
        id.complete = false;
    }
    for block::Leaf { node: leaf, .. } in &walk.leaves {
        if leaf.join("loop").is_dir() {
            // A loop device is a file on another device: that device is
            // named (so two loop devices on one disk are one device), but
            // the backing file's own file system is not judged here, so the
            // identity is never complete.
            id.complete = false;
            all &= backing_device(leaf).is_some_and(|d| add(id, d, hosted, depth + 1));
            continue;
        }
        match leaf_id(leaf, hosted) {
            Some((d, counts)) => {
                if !counts {
                    id.complete = false;
                }
                if !id.devices.contains(&d) {
                    id.devices.push(d);
                }
            }
            None => {
                id.complete = false;
                all = false;
            }
        }
    }
    all
}

/// The device holding a loop device's backing file. The path is the one
/// the kernel recorded at setup, read in this process's mount namespace: a
/// backing path that is now a link, or names nothing, gives no answer (a
/// file renamed or replaced since setup could be on another device). A
/// backing file renamed within its file system still resolves to that file
/// system's device, which is the one that matters.
fn backing_device(leaf: &Path) -> Option<(u32, u32)> {
    let file = read_sysfs(&leaf.join("loop/backing_file"))?;
    // The kernel appends " (deleted)" to a backing file that was unlinked:
    // its device is still the one it was on, but its path names nothing.
    if file.ends_with("(deleted)") {
        return None;
    }
    let md = std::fs::symlink_metadata(PathBuf::from(file)).ok()?;
    if md.file_type().is_symlink() {
        return None;
    }
    Some(split_dev(md.dev()))
}

/// A leaf disk's node and names, and whether it counts toward a complete
/// identity ([`leaf_counts`]); `None` when its node cannot be read.
fn leaf_id(leaf: &Path, hosted: bool) -> Option<(DeviceId, bool)> {
    let facts = block::leaf_facts(leaf);
    let (major, minor) = parse_dev(&read_sysfs(&leaf.join("dev"))?)?;
    let mut d = DeviceId::node(DeviceNode::Linux { major, minor });
    // The namespace's or LUN's world-wide id, then the controller's or
    // device's serial and, for NVMe, the subsystem's name: two namespaces of
    // one controller share the serial and the NQN.
    for attr in ["wwid", "device/wwid"] {
        if let Some(v) = read_sysfs(&leaf.join(attr)) {
            d.add_name(&v);
        }
    }
    let before = d.names.len();
    for attr in ["device/serial", "device/subsysnqn"] {
        if let Some(v) = read_sysfs(&leaf.join(attr)) {
            d.add_name(&v);
        }
    }
    if facts.bus == Bus::Usb {
        let path = std::fs::canonicalize(leaf.join("device")).ok();
        if let Some(b) = path.and_then(|p| usb_bridge(&p.to_string_lossy())) {
            d.add_name(&b);
        }
    }
    let named = d.names.len() > before;
    let counts = leaf_counts(facts.bus, hosted, named) && !cloud_volume(facts.model.as_deref());
    Some((d, counts))
}

/// Most members read from one btrfs file system's sysfs directory.
const MEMBERS_MAX: usize = 64;

/// The whole disks a btrfs file system's members live on, `fd` an open file
/// on it: its fsid from `BTRFS_IOC_FS_INFO` (any subvolume answers for the
/// file system), then every member in `/sys/fs/btrfs/<fsid>/devices/`, each
/// walked as any device. Empty when any of it cannot be read (no sysfs in a
/// container, a denied ioctl, one member unreadable): pacing then treats the
/// store as unknown, never as on fewer disks than it is.
pub(crate) fn btrfs_members(fd: std::os::fd::RawFd, hosted: bool) -> Vec<DeviceId> {
    let Ok(fsid) = crate::sys::btrfs_fsid(fd) else {
        return Vec::new();
    };
    members_in(Path::new("/sys/fs/btrfs"), &fsid, |dev| {
        whole(|id| add(id, dev, hosted, 0))
    })
}

/// The disks `add` puts in an identity, or none unless it says they are all
/// there. A bcache device never says so, its cache attached or not. A loop
/// device's backing file is taken to be on the device its file system
/// names: one on an XFS realtime device or a second F2FS device is not
/// seen (pacing only).
fn whole(add: impl FnOnce(&mut DeviceIdentity) -> bool) -> Vec<DeviceId> {
    let mut id = DeviceIdentity::unknown();
    if add(&mut id) { id.devices } else { Vec::new() }
}

/// The members under `root/<fsid as a UUID>/devices/`: each entry's `dev`
/// (`major:minor`) given to `walk`, the devices it returns gathered once
/// each. Empty when the directory, or any one entry, cannot be read, when
/// an entry's walk names no device, or when there are more than
/// [`MEMBERS_MAX`] entries: a partial list would pace the store apart from a
/// disk it shares.
pub(crate) fn members_in(
    root: &Path,
    fsid: &[u8; 16],
    walk: impl Fn((u32, u32)) -> Vec<DeviceId>,
) -> Vec<DeviceId> {
    let mut uuid = String::with_capacity(36);
    for (i, b) in fsid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        uuid.push_str(&format!("{b:02x}"));
    }
    let Ok(entries) = std::fs::read_dir(root.join(uuid).join("devices")) else {
        return Vec::new();
    };
    let mut out: Vec<DeviceId> = Vec::new();
    for (n, e) in entries.enumerate() {
        if n >= MEMBERS_MAX {
            return Vec::new();
        }
        let Ok(e) = e else {
            return Vec::new();
        };
        let Some(dev) = read_sysfs(&e.path().join("dev")).and_then(|s| parse_dev(&s)) else {
            return Vec::new();
        };
        let found = walk(dev);
        if found.is_empty() {
            return Vec::new();
        }
        for d in found {
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

/// Parses sysfs `dev` (`major:minor`).
pub(crate) fn parse_dev(s: &str) -> Option<(u32, u32)> {
    let (a, b) = s.trim().split_once(':')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixture `/sys/fs/btrfs` with one file system whose members are
    /// `devs` (name, `dev` contents).
    fn btrfs_fixture(tag: &str, fsid: &[u8; 16], devs: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("sio-btrfs-{tag}-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&root);
        let mut uuid = String::new();
        for (i, b) in fsid.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                uuid.push('-');
            }
            uuid.push_str(&format!("{b:02x}"));
        }
        for (name, dev) in devs {
            let d = root.join(&uuid).join("devices").join(name);
            assert!(std::fs::create_dir_all(&d).is_ok());
            assert!(std::fs::write(d.join("dev"), dev).is_ok());
        }
        assert!(std::fs::create_dir_all(root.join(&uuid).join("devices")).is_ok());
        root
    }

    /// The fixture walk: a partition `8:N` lives on the disk `8:(N & !15)`.
    fn disk_of(dev: (u32, u32)) -> Vec<DeviceId> {
        vec![DeviceId::node(DeviceNode::Linux {
            major: dev.0,
            minor: dev.1 & !15,
        })]
    }

    const FSID: [u8; 16] = [
        0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd,
        0xef,
    ];

    #[test]
    fn test_btrfs_members_are_read_from_the_fsid_directory() {
        let root = btrfs_fixture("one", &FSID, &[("sda2", "8:2\n")]);
        assert!(root.join("12345678-9abc-def0-0123-456789abcdef").is_dir());
        let m = members_in(&root, &FSID, disk_of);
        assert_eq!(m, disk_of((8, 0)));
        let _gone = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_btrfs_members_of_two_disks_are_both_named_once() {
        let root = btrfs_fixture(
            "two",
            &FSID,
            &[("sda2", "8:2\n"), ("sda3", "8:3\n"), ("sdb", "8:16\n")],
        );
        let mut m = members_in(&root, &FSID, disk_of);
        m.sort_by_key(|d| format!("{:?}", d.node));
        assert_eq!(m.len(), 2, "{m:?}");
        assert!(m.contains(&disk_of((8, 0))[0]) && m.contains(&disk_of((8, 16))[0]));
        let _gone = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_btrfs_members_with_one_unreadable_give_nothing() {
        let root = btrfs_fixture(
            "part",
            &FSID,
            &[("sda2", "8:2\n"), ("sdb", "eight:sixteen")],
        );
        assert!(members_in(&root, &FSID, disk_of).is_empty());
        // A member the walk names nothing for (a hidden device) is as bad.
        let root2 = btrfs_fixture("hidden", &FSID, &[("sda2", "8:2\n"), ("sdb", "8:16\n")]);
        let walk = |d: (u32, u32)| if d.1 == 16 { Vec::new() } else { disk_of(d) };
        assert!(members_in(&root2, &FSID, walk).is_empty());
        let _gone = (
            std::fs::remove_dir_all(&root),
            std::fs::remove_dir_all(&root2),
        );
    }

    #[test]
    fn test_btrfs_members_past_the_bound_give_nothing() {
        let names: Vec<String> = (0..=MEMBERS_MAX).map(|i| format!("d{i}")).collect();
        let devs: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "8:0\n")).collect();
        let root = btrfs_fixture("many", &FSID, &devs);
        assert!(members_in(&root, &FSID, disk_of).is_empty());
        let _gone = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_btrfs_members_missing_or_malformed_give_nothing() {
        let root = btrfs_fixture("bad", &FSID, &[("sda2", "eight:two"), ("sdb", "")]);
        assert!(members_in(&root, &FSID, disk_of).is_empty());
        let other = [0u8; 16];
        assert!(members_in(&root, &other, disk_of).is_empty());
        assert!(members_in(Path::new("/nonexistent-sio"), &FSID, disk_of).is_empty());
        let _gone = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_parse_dev_reads_major_and_minor() {
        assert_eq!(parse_dev("259:0\n"), Some((259, 0)));
        assert_eq!(parse_dev("8:16"), Some((8, 16)));
        assert_eq!(parse_dev("8"), None);
        assert_eq!(parse_dev("a:1"), None);
    }

    /// A fixture sysfs `block` directory: a loop device whose backing
    /// file names nothing (`loop0`), two paths to one LUN (`sda`, `sdb`:
    /// different nodes, one WWID) under a dm-multipath device (`dm-0`),
    /// and a disk of another LUN (`sdc`).
    fn sysfs_fixture(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("sio-sysfs-{tag}-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&root);
        let block = root.join("block");
        let file = |rel: &str, body: &str| {
            let p = block.join(rel);
            assert!(std::fs::create_dir_all(p.parent().unwrap_or(&block)).is_ok());
            assert!(std::fs::write(&p, body).is_ok());
        };
        file("loop0/dev", "7:0\n");
        file("loop0/loop/backing_file", "/nonexistent/sio-backing-file\n");
        file("sda/dev", "8:0\n");
        file("sda/device/wwid", "naa.6001405123456789\n");
        file("sdb/dev", "8:16\n");
        file("sdb/device/wwid", "naa.6001405123456789\n");
        file("sdc/dev", "8:32\n");
        file("sdc/device/wwid", "naa.600140598765432a\n");
        file("dm-0/dev", "253:0\n");
        file("dm-0/dm/uuid", "mpath-36001405123456789\n");
        file("dm-0/dm/name", "mpatha\n");
        assert!(std::fs::create_dir_all(block.join("dm-0/slaves")).is_ok());
        for s in ["sda", "sdb"] {
            assert!(
                std::os::unix::fs::symlink(format!("../../{s}"), block.join("dm-0/slaves").join(s))
                    .is_ok()
            );
        }
        root
    }

    /// The identity of the fixture node `name`, its walk started complete.
    fn fixture_identity(root: &Path, name: &str) -> DeviceIdentity {
        fixture_walk(root, name).0
    }

    /// As [`fixture_identity`], with whether every disk was named.
    fn fixture_walk(root: &Path, name: &str) -> (DeviceIdentity, bool) {
        let node = std::fs::canonicalize(root.join("block").join(name));
        assert!(node.is_ok(), "{name}");
        let walk = block::walk_at(node.unwrap_or_default());
        let mut id = DeviceIdentity {
            devices: Vec::new(),
            complete: true,
        };
        let all = add_walk(&mut id, &walk, false, 0);
        (id, all)
    }

    /// Arrays over SATA disks, each of which counts alone: the identity is
    /// complete for the array seen whole, and never where a member was not
    /// reached, one may be hidden, or the layer is not known.
    #[test]
    fn test_an_array_not_seen_whole_is_never_complete() {
        let root = std::env::temp_dir().join(format!("sio-sysfs-array-{}", std::process::id()));
        let _gone = std::fs::remove_dir_all(&root);
        let file = |rel: &str, body: &str| {
            let p = root.join(rel);
            assert!(std::fs::create_dir_all(p.parent().unwrap_or(&root)).is_ok());
            assert!(std::fs::write(&p, body).is_ok());
        };
        file("ata1/block/sda/dev", "8:0\n");
        file("ata2/block/sdb/dev", "8:16\n");
        // A disk whose number cannot be read: seen, never named.
        file("ata3/block/sdc/size", "8\n");
        file("block/whole/md/level", "raid1\n");
        file("block/dangling/md/level", "raid1\n");
        file("block/unnamed/md/level", "raid1\n");
        file(
            "block/cached/bcache/cache_mode",
            "writethrough [writeback]\n",
        );
        file("block/unknown/dm/name", "x\n");
        file("block/unknown/dm/uuid", "SOMETHING-1\n");
        let member = |node: &str, slave: &str, at: &str| {
            let d = root.join("block").join(node).join("slaves");
            assert!(std::fs::create_dir_all(&d).is_ok());
            assert!(std::os::unix::fs::symlink(root.join(at), d.join(slave)).is_ok());
        };
        for node in ["whole", "dangling", "unnamed", "cached", "unknown"] {
            member(node, "sda", "ata1/block/sda");
        }
        member("whole", "sdb", "ata2/block/sdb");
        member("dangling", "sdb", "nowhere/sdb");
        member("unnamed", "sdc", "ata3/block/sdc");
        // Node, disks named, complete, every disk named.
        for (node, disks, complete, all) in [
            ("whole", 2, true, true),
            ("dangling", 1, false, false),
            ("unnamed", 1, false, false),
            ("cached", 1, false, false),
            ("unknown", 1, false, true),
        ] {
            let (id, named) = fixture_walk(&root, node);
            assert_eq!(
                (id.devices.len(), id.complete, named),
                (disks, complete, all),
                "{node}: {id:?}"
            );
            // A btrfs member there: every disk, or none.
            let list = whole(|to| {
                *to = id.clone();
                named
            });
            assert_eq!(list.len(), if all { disks } else { 0 }, "{node}");
        }
        let _gone = std::fs::remove_dir_all(&root);
    }

    /// A loop device leaf (its backing file naming nothing) leaves the
    /// identity incomplete, naming no device.
    #[test]
    fn test_a_loop_leaf_gives_an_incomplete_identity() {
        let root = sysfs_fixture("loop");
        let (id, all) = fixture_walk(&root, "loop0");
        assert!(!all, "its backing device is not known");
        assert!(!id.complete);
        assert!(id.devices.is_empty(), "{id:?}");
        let _gone = std::fs::remove_dir_all(&root);
    }

    /// Two dm-multipath paths to one LUN: the multipath device's walk
    /// reaches both, different nodes sharing one WWID, so even complete
    /// identities of one path each are never distinct; a disk of another
    /// LUN is.
    #[test]
    fn test_two_multipath_paths_to_one_lun_are_never_distinct() {
        let root = sysfs_fixture("mpath");
        let all = fixture_identity(&root, "dm-0");
        assert_eq!(all.devices.len(), 2, "{all:?}");
        let (a, b) = (&all.devices[0], &all.devices[1]);
        assert_ne!(a.node, b.node);
        assert!(
            a.names.contains(&"naa.6001405123456789".to_owned()),
            "{a:?}"
        );
        assert_eq!(a.names, b.names);
        let one = |d: &DeviceId| DeviceIdentity {
            devices: vec![d.clone()],
            complete: true,
        };
        assert!(!one(a).distinct(&one(b)), "two paths to one LUN");
        let other = fixture_identity(&root, "sdc");
        assert!(one(a).distinct(&one(&other.devices[0])), "another LUN");
        let _gone = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_an_anonymous_device_is_unknown() {
        let cx = Context {
            hosted: false,
            single_device: true,
        };
        let id = of((0, 42), cx);
        assert!(!id.complete);
        assert!(id.devices.is_empty());
    }

    #[test]
    fn test_only_disks_seen_whole_count() {
        // Bare metal.
        assert!(leaf_counts(Bus::Nvme, false, true));
        assert!(!leaf_counts(Bus::Nvme, false, false), "no controller name");
        assert!(leaf_counts(Bus::Usb, false, true));
        assert!(!leaf_counts(Bus::Usb, false, false), "no bridge name");
        assert!(leaf_counts(Bus::Sata, false, false));
        for bus in [Bus::Scsi, Bus::Unknown, Bus::Virtual, Bus::Remote, Bus::Ram] {
            assert!(!leaf_counts(bus, false, true), "{bus:?}");
        }
        // Nothing counts in a guest.
        for bus in [Bus::Nvme, Bus::Sata, Bus::Usb, Bus::Ram] {
            assert!(!leaf_counts(bus, true, true), "{bus:?}");
        }
    }

    #[test]
    fn test_luns_behind_one_usb_bridge_share_its_name() {
        let a = "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0";
        let b = "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:1";
        let c = "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-2/2-2:1.0/host7/target7:0:0/7:0:0:0";
        assert_eq!(usb_bridge(a), usb_bridge(b));
        assert_ne!(usb_bridge(a), usb_bridge(c));
        assert!(usb_bridge(a).is_some());
        assert_eq!(
            usb_bridge("/sys/devices/pci0000:00/0000:00:1f.2/ata1/host0/target0:0:0/0:0:0:0"),
            None
        );
        assert_eq!(usb_bridge("/sys/devices/virtual/block/nullb0"), None);
    }

    #[test]
    fn test_only_an_internal_ext4_journal_counts() {
        let e = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(jbd2_internal(&e(&["sda1-8"]), "sda1"));
        assert!(jbd2_internal(&e(&["nvme0n1p2-8", "sdb1-8"]), "nvme0n1p2"));
        assert!(!jbd2_internal(&e(&["sdb2"]), "sda1"), "an external journal");
        assert!(!jbd2_internal(&e(&["sda10-8"]), "sda1"));
        assert!(!jbd2_internal(&e(&["sda1-"]), "sda1"));
        // A neighbour's name that only starts with this one (`sda18`).
        assert!(!jbd2_internal(&e(&["sda18"]), "sda1"));
        assert!(!jbd2_internal(&[], "sda1"), "no journal");
    }

    #[test]
    fn test_only_ext4_and_xfs_on_one_device_count() {
        let plain = || Some("rw,attr2".to_owned());
        assert!(fs_counts(FsKind::Ext4, || None, || true));
        assert!(
            !fs_counts(FsKind::Ext4, plain, || false),
            "journal elsewhere or none"
        );
        assert!(fs_counts(FsKind::Xfs, plain, || false));
        assert!(!fs_counts(
            FsKind::Xfs,
            || Some("rw,logdev=/dev/sdb1".to_owned()),
            || true
        ));
        assert!(!fs_counts(FsKind::Xfs, || None, || true), "mount not found");
        for kind in [FsKind::Btrfs, FsKind::Tmpfs, FsKind::Network, FsKind::Other] {
            assert!(!fs_counts(kind, plain, || true), "{kind:?}");
        }
    }

    #[test]
    fn test_a_cloud_volume_behind_a_local_controller_is_named() {
        assert!(cloud_volume(Some("Amazon Elastic Block Store")));
        assert!(cloud_volume(Some("nvme_card-pd")));
        assert!(!cloud_volume(Some("Amazon EC2 NVMe Instance Storage")));
        assert!(!cloud_volume(Some("Samsung SSD 990 PRO 2TB")));
        assert!(!cloud_volume(None));
    }

    #[test]
    fn test_an_xfs_log_or_realtime_device_elsewhere_is_seen() {
        assert!(xfs_uses_other_devices("rw,attr2,logdev=/dev/sdb1,noquota"));
        assert!(xfs_uses_other_devices("rw,rtdev=/dev/sdc"));
        assert!(!xfs_uses_other_devices(
            "rw,attr2,inode64,logbufs=8,noquota"
        ));
        assert!(!xfs_uses_other_devices(""));
    }
}
