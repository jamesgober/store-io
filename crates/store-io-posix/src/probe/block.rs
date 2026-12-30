//! The block stack: the sysfs walk from a device number through partitions,
//! dm, md and loop devices to the leaf disk, the leaf's queue attributes, and
//! NVMe Identify, Get Features and SMART through the device node when it
//! can be opened. Unprivileged throughout; what cannot be read is listed in
//! `missing`.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use store_io_core::class::{Missing, MissingSet};
use store_io_core::evidence::{AtomicFields, Bus, OsCacheMode, Privilege, StackLayer, Tri};
use store_io_platform::RawResult;

use crate::sys;

/// Most layers walked below a filesystem.
const MAX_DEPTH: usize = 16;
/// Most sysfs nodes visited in one walk.
const MAX_NODES: usize = 1024;
/// Most `slaves/` entries considered per node.
const MAX_SLAVES: usize = 512;
/// Longest sysfs attribute read.
const SYSFS_READ_MAX: usize = 4096;
/// Longest string kept from a device (model, firmware).
const STRING_MAX: usize = 128;

/// Reads at most `max` bytes of a file, lossily as UTF-8.
pub(crate) fn read_bounded(path: &Path, max: usize) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    let _n = f.by_ref().take(max as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads a sysfs attribute, trimmed.
pub(crate) fn read_sysfs(path: &Path) -> Option<String> {
    read_bounded(path, SYSFS_READ_MAX).map(|s| s.trim().to_owned())
}

// ----- the walk -------------------------------------------------------------

/// A disk a walk reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Leaf {
    /// Its sysfs node.
    pub node: PathBuf,
    /// Whether the devices above it hand flushes down: `WriteBack` when all
    /// do (or none is above), `WriteThrough` when one of them drops them.
    /// The block layer drops a flush at the queue it enters, and a volume's
    /// queue keeps the mode its disks had when it was set up: a disk whose
    /// cache was turned on later gets none.
    pub above: OsCacheMode,
}

/// Result of a stack walk.
#[derive(Debug, Default)]
pub(crate) struct StackWalk {
    /// Layers in first-seen order, without duplicates.
    pub layers: Vec<StackLayer>,
    /// Every leaf disk reached, in walk order: the class is the weakest
    /// one's, and the device identity lists them all (PLANNING R5.2).
    pub leaves: Vec<Leaf>,
    /// The cache mode of the device the walk started at, when it is one
    /// built from others: `WriteBack` when a flush reaches its driver.
    top: Option<OsCacheMode>,
    /// A flush is dropped above a layer that may hold writes itself: it
    /// does not reach all that needs it, whatever `top` says.
    stopped: bool,
    /// A node could not be classified with confidence.
    pub uncertain: bool,
    /// An LVM RAID volume: its level, and so whether it has a write hole,
    /// is not known (its members all are).
    pub level_unknown: bool,
    /// A disk under the store was not reached: nothing is known of it.
    pub unseen: bool,
    /// A node has members the walk does not rely on seeing as slaves: a
    /// bcache device's cache, which in writeback mode holds acknowledged
    /// writes alone.
    pub hidden_members: bool,
}

impl StackWalk {
    /// The mode of the queue the file system's flushes enter, where that is
    /// a device built from others and one it takes reaches every layer that
    /// may hold writes; else `None`.
    pub(crate) fn top(&self) -> Option<OsCacheMode> {
        self.top.filter(|_| !self.stopped)
    }
}

/// Walks `/sys/dev/block/<major>:<minor>` down to the leaf devices.
pub(crate) fn walk(major: u32, minor: u32) -> Option<StackWalk> {
    let start = fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    Some(walk_at(start))
}

/// Walks from the canonical sysfs node `start` down to the leaf devices
/// (a test's fixture tree, or `walk`'s node).
pub(crate) fn walk_at(start: PathBuf) -> StackWalk {
    let mut w = StackWalk::default();
    let mut seen = HashMap::new();
    visit(&mut w, start, 0, OsCacheMode::WriteBack, &mut seen);
    w
}

fn push(w: &mut StackWalk, layer: StackLayer) {
    if !w.layers.contains(&layer) {
        w.layers.push(layer);
    }
}

/// The mode that hands down fewer flushes.
fn fewer_flushes(a: OsCacheMode, b: OsCacheMode) -> OsCacheMode {
    match (a, b) {
        (OsCacheMode::WriteThrough, _) | (_, OsCacheMode::WriteThrough) => {
            OsCacheMode::WriteThrough
        }
        (OsCacheMode::WriteBack, OsCacheMode::WriteBack) => OsCacheMode::WriteBack,
        _ => OsCacheMode::Unknown,
    }
}

/// `node`'s `queue/write_cache`.
fn queue_mode(node: &Path) -> Option<OsCacheMode> {
    read_sysfs(&node.join("queue/write_cache"))
        .as_deref()
        .map(parse_cache_mode)
}

/// Visits `node`, `above` telling what the devices over it do with flushes
/// ([`Leaf::above`]). `seen` holds every node visited with the least it was
/// visited with: a node is visited again only with less.
fn visit(
    w: &mut StackWalk,
    node: PathBuf,
    depth: usize,
    above: OsCacheMode,
    seen: &mut HashMap<PathBuf, OsCacheMode>,
) {
    // A partition is a linear window onto its parent disk.
    let node = if node.join("partition").is_file() {
        push(w, StackLayer::Linear);
        match node.parent() {
            Some(p) => p.to_path_buf(),
            None => {
                w.unseen = true;
                return;
            }
        }
    } else {
        node
    };
    let above = match seen.get(&node) {
        Some(&before) => {
            let least = fewer_flushes(before, above);
            if least == before {
                return;
            }
            least
        }
        None if depth > MAX_DEPTH || seen.len() >= MAX_NODES => {
            w.unseen = true;
            return;
        }
        None => above,
    };
    let _before = seen.insert(node.clone(), above);

    // A mapped device or an array is never itself a disk. One whose kind
    // cannot be read is one of unknown kind.
    let mut composed = false;
    // Whether it may keep a write in memory until a flush.
    let mut holds = false;
    if node.join("dm").is_dir() {
        composed = true;
        let name = read_sysfs(&node.join("dm/name")).unwrap_or_default();
        let uuid = read_sysfs(&node.join("dm/uuid")).unwrap_or_default();
        holds = dm_holds_writes(&name, &uuid);
        match classify_dm(&name, &uuid) {
            Some(l) => push(w, l),
            None if lvm_raid_member(&name, &uuid) => w.level_unknown = true,
            None => w.uncertain = true,
        }
    } else if node.join("md").is_dir() {
        composed = true;
        let level = read_sysfs(&node.join("md/level")).unwrap_or_default();
        let policy = read_sysfs(&node.join("md/consistency_policy"));
        let at = node.join("md/bitmap/backlog");
        let backlog = read_sysfs(&at);
        let c = classify_md(&level, policy.as_deref(), backlog.as_deref());
        if let Some(l) = c.layer {
            push(w, l);
        }
        if c.write_behind {
            push(w, StackLayer::WriteBehind);
        }
        // A backlog that is there and unreadable may be write-behind.
        if c.uncertain || (backlog.is_none() && at.exists()) {
            w.uncertain = true;
            holds = true;
        }
    } else if node.join("loop").is_dir() {
        push(w, StackLayer::Loop);
    }
    if node.join("bcache").is_dir() {
        w.hidden_members = true;
        holds = true;
        match read_sysfs(&node.join("bcache/cache_mode")) {
            Some(mode) if mode.contains("[writeback]") => push(w, StackLayer::WriteBackCache),
            // Its mode can be changed to writeback while the store is open.
            _ => w.uncertain = true,
        }
    }

    let mut slaves: Vec<PathBuf> = Vec::new();
    match fs::read_dir(node.join("slaves")) {
        Ok(rd) => {
            for e in rd.take(MAX_SLAVES + 1) {
                match e {
                    Ok(e) => slaves.push(e.path()),
                    Err(_) => w.unseen = true,
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => w.unseen = true,
    }
    // More members than the walk follows: the leaves it reports are not all
    // of them.
    if slaves.len() > MAX_SLAVES {
        w.unseen = true;
        slaves.truncate(MAX_SLAVES);
    }
    slaves.sort();
    if slaves.is_empty() {
        // Members the walk cannot see.
        w.unseen |= composed;
        match w.leaves.iter_mut().find(|l| l.node == node) {
            Some(l) => l.above = above,
            None => w.leaves.push(Leaf { node, above }),
        }
        return;
    }
    // Built from other disks by a driver this walk does not know, which may
    // be a network's.
    if !composed && !node.join("bcache").is_dir() {
        w.uncertain = true;
        holds = true;
        if name_bus(&file_name(&node)) == Some(Bus::Remote)
            && !w.leaves.iter().any(|l| l.node == node)
        {
            w.leaves.push(Leaf {
                node: node.clone(),
                above,
            });
        }
    }
    let own = queue_mode(&node).unwrap_or_default();
    if depth == 0 {
        w.top = Some(own);
    }
    let below = fewer_flushes(above, own);
    w.stopped |= holds && below != OsCacheMode::WriteBack;
    for s in slaves {
        match fs::canonicalize(&s) {
            Ok(real) => visit(w, real, depth + 1, below, seen),
            Err(_) => w.unseen = true,
        }
    }
}

/// Classifies a device-mapper node from its name and uuid (the target type
/// itself needs `dmsetup table`, which needs root).
pub(crate) fn classify_dm(name: &str, uuid: &str) -> Option<StackLayer> {
    let n = name.to_ascii_lowercase();
    let u = uuid.to_ascii_lowercase();
    // dm-integrity (alone, or under LUKS2) keeps its journal in memory
    // until a flush or its timer commits it.
    if u.starts_with("crypt-integrity-") || u.starts_with("crypt-subdev-") {
        return Some(StackLayer::WriteBackCache);
    }
    if u.starts_with("crypt-") {
        return Some(StackLayer::Crypt);
    }
    if u.starts_with("vdo-") || n.starts_with("vdo") {
        return Some(StackLayer::Dedupe);
    }
    if u.starts_with("mpath-") || u.starts_with("part") {
        return Some(StackLayer::Linear);
    }
    if u.starts_with("lvm-") && (u.ends_with("-vpool") || n.ends_with("_vdata")) {
        return Some(StackLayer::Dedupe);
    }
    if lvm_raid_member(name, uuid) {
        return None;
    }
    if u.starts_with("lvm-") {
        let thin = u.ends_with("-tpool")
            || u.ends_with("-tdata")
            || u.ends_with("-tmeta")
            || n.ends_with("-tpool")
            || n.contains("_tdata")
            || n.contains("_tmeta")
            || u.ends_with("-cow")
            || u.ends_with("-real")
            || n.ends_with("-cow")
            || n.ends_with("-real");
        if thin {
            return Some(StackLayer::Thin);
        }
        let cache = u.ends_with("-cpool")
            || u.ends_with("-cdata")
            || u.ends_with("-cmeta")
            || n.contains("_cdata")
            || n.contains("_cmeta")
            || n.contains("_cvol")
            || n.contains("_wcorig");
        if cache {
            return Some(StackLayer::WriteBackCache);
        }
        return Some(StackLayer::Linear);
    }
    None
}

/// Whether a device-mapper node is a member of an LVM RAID volume, whose
/// level (parity or not) needs `dmsetup table`.
fn lvm_raid_member(name: &str, uuid: &str) -> bool {
    let n = name.to_ascii_lowercase();
    uuid.to_ascii_lowercase().starts_with("lvm-")
        && (n.contains("_rimage_") || n.contains("_rmeta_"))
}

/// Whether a device-mapper node may keep a write, or what finds it again,
/// in memory until a flush reaches it: dm-integrity, VDO, a thin pool, a
/// node of unknown kind. The hidden volumes LVM builds a pool from
/// (`_tdata`, `_vdata`, a RAID member) are plain windows onto their disks.
fn dm_holds_writes(name: &str, uuid: &str) -> bool {
    let n = name.to_ascii_lowercase();
    let u = uuid.to_ascii_lowercase();
    match classify_dm(name, uuid) {
        None => !lvm_raid_member(name, uuid),
        Some(StackLayer::Dedupe) => !n.ends_with("_vdata"),
        Some(StackLayer::Thin) => u.ends_with("-tpool") || n.ends_with("-tpool"),
        Some(StackLayer::WriteBackCache) => u.starts_with("crypt-"),
        Some(_) => false,
    }
}

/// What an md array contributes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MdClass {
    pub layer: Option<StackLayer>,
    pub write_behind: bool,
    pub uncertain: bool,
}

/// Classifies an md array from `md/level`, `md/consistency_policy` and
/// `md/bitmap/backlog`.
pub(crate) fn classify_md(level: &str, policy: Option<&str>, backlog: Option<&str>) -> MdClass {
    let level = level.trim().to_ascii_lowercase();
    let write_behind = backlog
        .and_then(|b| b.trim().parse::<u64>().ok())
        .is_some_and(|b| b > 0);
    match level.as_str() {
        "raid0" | "raid1" | "raid10" | "0" | "1" | "10" => MdClass {
            layer: Some(StackLayer::Mirror),
            write_behind,
            uncertain: false,
        },
        "linear" => MdClass {
            layer: Some(StackLayer::Linear),
            write_behind,
            uncertain: false,
        },
        "raid4" | "raid5" | "raid6" | "4" | "5" | "6" => {
            let p = policy.map(|p| p.trim().to_ascii_lowercase());
            let protected = matches!(p.as_deref(), Some("ppl" | "journal"));
            MdClass {
                layer: Some(if protected {
                    StackLayer::ParityProtected
                } else {
                    StackLayer::ParityUnprotected
                }),
                write_behind,
                uncertain: p.is_none(),
            }
        }
        _ => MdClass {
            layer: None,
            write_behind,
            uncertain: true,
        },
    }
}

// ----- the leaf -------------------------------------------------------------

/// Facts read from the leaf disk's sysfs node.
#[derive(Debug, Default)]
pub(crate) struct LeafFacts {
    /// Kernel name (`sdd`, `nvme0n1`).
    pub name: String,
    /// `queue/write_cache`.
    pub cache_mode: OsCacheMode,
    /// Whether `queue/write_cache` could be read at all.
    pub cache_mode_read: bool,
    /// `queue/fua`.
    pub fua: Tri,
    /// `size` (512-byte sectors, whatever the block size) in bytes.
    pub capacity: Option<u64>,
    /// `queue/logical_block_size`.
    pub logical: u32,
    /// `queue/physical_block_size`.
    pub physical: u32,
    /// `queue/minimum_io_size`.
    pub io_min: u32,
    /// `queue/max_sectors_kb` (falling back to `max_hw_sectors_kb`) in bytes.
    pub max_transfer: u32,
    /// `device/model`.
    pub model: Option<String>,
    /// `device/firmware_rev` or `device/rev`.
    pub firmware: Option<String>,
    /// `device/vendor`.
    pub vendor: Option<String>,
    /// Nearest `numa_node` up the device path.
    pub numa: Option<u16>,
    /// Interconnect.
    pub bus: Bus,
    /// NVMe namespace id (`nsid`).
    pub nsid: Option<u32>,
    /// NVMe controller name (`nvme0`), the char node to try second.
    pub ctrl: Option<String>,
}

/// Reads the leaf's attributes.
pub(crate) fn leaf_facts(leaf: &Path) -> LeafFacts {
    let q = leaf.join("queue");
    let name = file_name(leaf);
    let cache = queue_mode(leaf);
    let dev = leaf.join("device");
    let model = read_sysfs(&dev.join("model")).and_then(|s| clean(&s));
    let vendor = read_sysfs(&dev.join("vendor")).and_then(|s| clean(&s));
    let firmware = read_sysfs(&dev.join("firmware_rev"))
        .or_else(|| read_sysfs(&dev.join("rev")))
        .and_then(|s| clean(&s));
    let real = fs::canonicalize(leaf).unwrap_or_else(|_| leaf.to_path_buf());
    let path = real.to_string_lossy().into_owned();
    let ctrls = fs::canonicalize(&dev)
        .map(|d| nvme_controllers(&d))
        .unwrap_or_default();
    let transports = controller_transports(&ctrls);
    let ctrl = ctrls
        .first()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    LeafFacts {
        cache_mode: cache.unwrap_or_default(),
        cache_mode_read: cache.is_some(),
        fua: read_sysfs(&q.join("fua"))
            .as_deref()
            .map_or(Tri::Unknown, parse_flag01),
        capacity: read_sysfs(&leaf.join("size"))
            .as_deref()
            .and_then(parse_sectors),
        logical: read_sysfs(&q.join("logical_block_size"))
            .as_deref()
            .and_then(parse_u32)
            .unwrap_or(0),
        physical: read_sysfs(&q.join("physical_block_size"))
            .as_deref()
            .and_then(parse_u32)
            .unwrap_or(0),
        io_min: read_sysfs(&q.join("minimum_io_size"))
            .as_deref()
            .and_then(parse_u32)
            .unwrap_or(0),
        max_transfer: read_sysfs(&q.join("max_sectors_kb"))
            .as_deref()
            .and_then(sectors_kb_to_bytes)
            .or_else(|| {
                read_sysfs(&q.join("max_hw_sectors_kb"))
                    .as_deref()
                    .and_then(sectors_kb_to_bytes)
            })
            .unwrap_or(0),
        numa: numa_node(&real),
        bus: if scsi_host_driver(&path).is_some_and(|d| remote_scsi_driver(&d)) {
            Bus::Remote
        } else {
            bus_for(
                &name,
                &path,
                &transports.iter().map(String::as_str).collect::<Vec<_>>(),
                vendor.as_deref(),
                model.as_deref(),
            )
        },
        nsid: read_sysfs(&leaf.join("nsid"))
            .as_deref()
            .and_then(parse_u32),
        ctrl,
        name,
        model,
        firmware,
        vendor,
    }
}

/// A disk's `size`: 512-byte sectors, in bytes.
fn parse_sectors(s: &str) -> Option<u64> {
    s.trim().parse::<u64>().ok()?.checked_mul(512)
}

/// `queue/write_cache` values.
pub(crate) fn parse_cache_mode(s: &str) -> OsCacheMode {
    match s.trim() {
        "write back" => OsCacheMode::WriteBack,
        "write through" => OsCacheMode::WriteThrough,
        _ => OsCacheMode::Unknown,
    }
}

/// A `0` / `1` attribute.
pub(crate) fn parse_flag01(s: &str) -> Tri {
    match s.trim() {
        "1" => Tri::Yes,
        "0" => Tri::No,
        _ => Tri::Unknown,
    }
}

/// A decimal attribute that fits a `u32`.
pub(crate) fn parse_u32(s: &str) -> Option<u32> {
    s.trim().parse().ok()
}

/// `*_sectors_kb` in bytes, saturating.
pub(crate) fn sectors_kb_to_bytes(s: &str) -> Option<u32> {
    parse_u32(s).map(|kb| kb.saturating_mul(1024))
}

/// A `numa_node` value; negative means none.
pub(crate) fn parse_numa(s: &str) -> Option<u16> {
    s.trim()
        .parse::<i32>()
        .ok()
        .filter(|n| *n >= 0)
        .and_then(|n| u16::try_from(n).ok())
}

fn numa_node(real: &Path) -> Option<u16> {
    let mut p = Some(real);
    for _ in 0..16 {
        let dir = p?;
        if let Some(v) = read_sysfs(&dir.join("numa_node")) {
            return parse_numa(&v);
        }
        p = dir.parent();
    }
    None
}

/// A printable ASCII string, trimmed, bounded, or `None` if empty.
pub(crate) fn clean(s: &str) -> Option<String> {
    let t: String = s
        .chars()
        .take(STRING_MAX)
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect();
    let t = t.trim().to_owned();
    if t.is_empty() { None } else { Some(t) }
}

/// Whether a leaf is an NVMe namespace known to be local: only then do its
/// controller's Identify and SMART pages describe the device the store's
/// data lands on (a remote target's, or one over a transport that could
/// not be read, could vouch for no volatile cache it does not control).
pub(crate) fn local_nvme(leaf: &LeafFacts) -> bool {
    leaf.name.starts_with("nvme") && leaf.bus == Bus::Nvme
}

/// The NVMe controllers behind a namespace's `device`: the controller itself
/// (`nvme0`), or, for a namespace of a multipath subsystem (`device` is
/// `nvme-subsys0`), every controller the subsystem links to. Empty when
/// `device` is neither.
fn nvme_controllers(device: &Path) -> Vec<PathBuf> {
    let is_ctrl = |n: &str| {
        n.strip_prefix("nvme")
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    };
    let name = device
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if is_ctrl(&name) {
        return vec![device.to_path_buf()];
    }
    if !name.starts_with("nvme-subsys") {
        return Vec::new();
    }
    let mut ctrls: Vec<PathBuf> = fs::read_dir(device)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| is_ctrl(&e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    ctrls.sort();
    ctrls
}

/// The driver of the SCSI host above a device (`/sys/class/scsi_host/hostN/
/// proc_name`, the `hostN` named in its sysfs path), if it has one.
fn scsi_host_driver(path: &str) -> Option<String> {
    let host = path.split('/').find(|c| {
        c.strip_prefix("host")
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    })?;
    read_sysfs(
        &Path::new("/sys/class/scsi_host")
            .join(host)
            .join("proc_name"),
    )
    .map(|d| d.trim().to_owned())
}

/// Whether a SCSI host driver reaches its disks over a network or fabric:
/// SRP, iSCSI (software, iSER, offload HBAs) and Fibre Channel HBAs. A
/// backstop for a path that names no iSCSI session or FC remote port (an
/// SRP target's port sits beside its SCSI target, not above it).
pub(crate) fn remote_scsi_driver(driver: &str) -> bool {
    matches!(
        driver,
        "ib_srp"
            | "iscsi_tcp"
            | "iscsi_iser"
            | "qla4xxx"
            | "bnx2i"
            | "be2iscsi"
            | "cxgb3i"
            | "cxgb4i"
            | "qedi"
            | "lpfc"
            | "qla2xxx"
            | "qedf"
            | "bfa"
            | "fnic"
            | "zfcp"
            | "fcoe"
            | "bnx2fc"
            | "csiostor"
            | "ibmvfc"
    )
}

/// Every controller's `transport`, or none if one of them cannot be read
/// (one unreadable path of a multipath namespace leaves it unknown).
fn controller_transports(ctrls: &[PathBuf]) -> Vec<String> {
    ctrls
        .iter()
        .map(|c| read_sysfs(&c.join("transport")).map(|t| t.trim().to_owned()))
        .collect::<Option<_>>()
        .unwrap_or_default()
}

/// The bus a kernel name alone tells.
fn name_bus(name: &str) -> Option<Bus> {
    // Memory only: RAM disks, and null_blk (in memory, or nowhere).
    if name.starts_with("ram") || name.starts_with("zram") || name.starts_with("nullb") {
        return Some(Bus::Ram);
    }
    // Devices another system or a server keeps: NBD, Ceph RBD, RNBD (RDMA),
    // DRBD (replicated over the network), ATA over Ethernet, ublk (a
    // user-space server), s390 DASD (channel-attached), PowerFlex and
    // Portworx volumes.
    if [
        "nbd", "rbd", "rnbd", "drbd", "etherd!", "ublkb", "dasd", "scini", "pxd",
    ]
    .iter()
    .any(|p| name.starts_with(p))
    {
        return Some(Bus::Remote);
    }
    (name.starts_with("vd") || name.starts_with("xvd")).then_some(Bus::Virtual)
}

/// The last component of a sysfs node's path: its kernel name.
fn file_name(node: &Path) -> String {
    node.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The interconnect from the kernel name, the sysfs device path, the NVMe
/// controllers' transports (empty if unknown), and the SCSI vendor and
/// model.
pub(crate) fn bus_for(
    name: &str,
    path: &str,
    transports: &[&str],
    vendor: Option<&str>,
    model: Option<&str>,
) -> Bus {
    let p = path.to_ascii_lowercase();
    let v = vendor.unwrap_or("").to_ascii_lowercase();
    let m = model.unwrap_or("").to_ascii_lowercase();
    if name.starts_with("nvme") {
        // Local only when every controller is known to be: `pcie`, or Apple
        // silicon's `apple-nvme`. Over `tcp`, `rdma`, `fc` or `loop` the
        // namespace is a remote target's; a transport that cannot be read
        // leaves the bus unknown (and no NVMe-derived untorn unit).
        return if transports.is_empty() {
            Bus::Unknown
        } else if transports
            .iter()
            .all(|t| matches!(*t, "pcie" | "apple-nvme"))
        {
            Bus::Nvme
        } else {
            Bus::Remote
        };
    }
    if let Some(bus) = name_bus(name) {
        return bus;
    }
    // An iSCSI session (`session3`) or a Fibre Channel remote port
    // (`rport-5:0-2`) above the SCSI target.
    if p.split('/').any(|c| {
        c.strip_prefix("session")
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
            || c.starts_with("rport-")
    }) {
        return Bus::Remote;
    }
    if p.contains("/usb") {
        return Bus::Usb;
    }
    if v.contains("msft")
        || v.contains("vmware")
        || v.contains("qemu")
        || m.contains("virtual")
        || m.contains("qemu")
        || p.contains("vmbus")
        || p.contains("virtio")
        || p.contains("/xen")
    {
        return Bus::Virtual;
    }
    if p.contains("/ata") {
        return Bus::Sata;
    }
    if name.starts_with("sd") || name.starts_with("sr") || p.contains("scsi") {
        return Bus::Scsi;
    }
    Bus::Unknown
}

// ----- NVMe -----------------------------------------------------------------

/// Device facts from NVMe admin commands, with what could not be read.
#[derive(Debug)]
pub(crate) struct NvmeFacts {
    pub cache_present: Tri,
    pub cache_enabled: Tri,
    pub atomic: AtomicFields,
    pub multi_controller: bool,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub backup_failed: Tri,
    pub missing: MissingSet,
    pub privilege: Privilege,
}

impl Default for NvmeFacts {
    fn default() -> Self {
        Self {
            cache_present: Tri::Unknown,
            cache_enabled: Tri::Unknown,
            atomic: AtomicFields::default(),
            multi_controller: false,
            model: None,
            firmware: None,
            backup_failed: Tri::Unknown,
            missing: MissingSet::new(),
            privilege: Privilege::Unprivileged,
        }
    }
}

const NVME_ADMIN_GET_LOG_PAGE: u8 = 0x02;
const NVME_ADMIN_IDENTIFY: u8 = 0x06;
const NVME_ADMIN_GET_FEATURES: u8 = 0x0A;
const NVME_FEAT_VOLATILE_WC: u32 = 0x06;
const NVME_LOG_SMART: u32 = 0x02;
const NVME_IDENTIFY_LEN: usize = 4096;
const NVME_SMART_LEN: usize = 512;

/// Identify, Get Features and SMART through `/dev/<ns>` or `/dev/<ctrl>`,
/// whichever opens. Not an NVMe leaf, or no openable node: everything is
/// listed as missing.
pub(crate) fn nvme_facts(leaf: &LeafFacts) -> NvmeFacts {
    let mut f = NvmeFacts::default();
    let all = [
        Missing::Identify,
        Missing::Smart,
        Missing::CachePresence,
        Missing::CacheEnabled,
        Missing::AtomicFields,
    ];
    if !local_nvme(leaf) {
        for m in all {
            f.missing.insert(m);
        }
        return f;
    }
    let Ok(node) = nvme_node(leaf) else {
        for m in all {
            f.missing.insert(m);
        }
        return f;
    };
    let fd = node.as_raw_fd();
    let mut data = vec![0u8; NVME_IDENTIFY_LEN];

    match nvme_controller(fd) {
        Some(c) => {
            f.cache_present = if c.vwc & 1 != 0 { Tri::Yes } else { Tri::No };
            if c.vwc & 1 == 0 {
                f.cache_enabled = Tri::No;
            }
            f.atomic.awupf = Some(c.awupf);
            f.multi_controller = c.cmic & 0x2 != 0;
            f.model = c.model;
            f.firmware = c.firmware;
        }
        None => {
            f.missing.insert(Missing::Identify);
            f.missing.insert(Missing::CachePresence);
        }
    }

    match leaf.nsid {
        Some(nsid) => {
            data.fill(0);
            let mut cmd = sys::NvmeAdminCmd {
                opcode: NVME_ADMIN_IDENTIFY,
                nsid,
                cdw10: 0,
                ..sys::NvmeAdminCmd::default()
            };
            match sys::nvme_admin(fd, &mut cmd, &mut data)
                .ok()
                .and_then(|()| parse_id_ns(&data))
            {
                Some(n) => {
                    f.atomic.nsabp = n.nsfeat & 0x2 != 0;
                    f.atomic.nawupf = n.nawupf;
                    f.atomic.nabspf = n.nabspf;
                    f.atomic.nabo = n.nabo;
                }
                None => f.missing.insert(Missing::AtomicFields),
            }
        }
        None => f.missing.insert(Missing::AtomicFields),
    }

    if f.cache_enabled == Tri::Unknown {
        let mut cmd = sys::NvmeAdminCmd {
            opcode: NVME_ADMIN_GET_FEATURES,
            cdw10: NVME_FEAT_VOLATILE_WC,
            ..sys::NvmeAdminCmd::default()
        };
        match sys::nvme_admin(fd, &mut cmd, &mut []) {
            Ok(()) => {
                f.cache_enabled = if cmd.result & 1 != 0 {
                    Tri::Yes
                } else {
                    Tri::No
                }
            }
            Err(_) => f.missing.insert(Missing::CacheEnabled),
        }
    }

    match nvme_backup_failed(fd) {
        Ok(failed) if failed != Tri::Unknown => {
            f.backup_failed = failed;
            f.privilege = Privilege::Full;
        }
        _ => f.missing.insert(Missing::Smart),
    }
    f
}

/// The device node of an NVMe leaf, its namespace's or its controller's,
/// whichever opens.
pub(crate) fn nvme_node(leaf: &LeafFacts) -> std::io::Result<fs::File> {
    let open = |name: &str| {
        fs::OpenOptions::new()
            .read(true)
            .open(format!("/dev/{name}"))
    };
    open(&leaf.name).or_else(|e| match &leaf.ctrl {
        Some(c) => open(c).map_err(|_| e),
        None => Err(e),
    })
}

/// Identify Controller, asked of the drive.
pub(crate) fn nvme_controller(fd: RawFd) -> Option<IdCtrl> {
    let mut data = vec![0u8; NVME_IDENTIFY_LEN];
    let mut cmd = sys::NvmeAdminCmd {
        opcode: NVME_ADMIN_IDENTIFY,
        nsid: 0,
        cdw10: 1,
        ..sys::NvmeAdminCmd::default()
    };
    sys::nvme_admin(fd, &mut cmd, &mut data).ok()?;
    parse_id_ctrl(&data)
}

/// Whether the health log says that the backup of the volatile memory has
/// failed (critical warning, bit 4). Get Log Page needs `CAP_SYS_ADMIN` at
/// each call, whoever opened the node.
pub(crate) fn nvme_backup_failed(fd: RawFd) -> RawResult<Tri> {
    let mut smart = vec![0u8; NVME_SMART_LEN];
    let mut cmd = sys::NvmeAdminCmd {
        opcode: NVME_ADMIN_GET_LOG_PAGE,
        nsid: 0xFFFF_FFFF,
        cdw10: ((NVME_SMART_LEN as u32 / 4 - 1) << 16) | NVME_LOG_SMART,
        ..sys::NvmeAdminCmd::default()
    };
    sys::nvme_admin(fd, &mut cmd, &mut smart)?;
    Ok(backup_failed_in(&smart))
}

/// What a health log says of the backup of the volatile memory: critical
/// warning, bit 4 alone. `Unknown` for a log that is not whole.
fn backup_failed_in(log: &[u8]) -> Tri {
    match parse_smart(log) {
        Some(cw) if cw & 0x10 != 0 => Tri::Yes,
        Some(_) => Tri::No,
        None => Tri::Unknown,
    }
}

/// Identify Controller fields the probe uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdCtrl {
    /// Byte 525: bit 0 VWCP.
    pub vwc: u8,
    /// Bytes 529:528, 0-based logical blocks.
    pub awupf: u16,
    /// Byte 76: bit 1 multiple controllers.
    pub cmic: u8,
    /// Byte 77.
    pub mdts: u8,
    /// Bytes 63:24.
    pub model: Option<String>,
    /// Bytes 71:64.
    pub firmware: Option<String>,
}

/// Parses a 4096-byte Identify Controller structure.
pub(crate) fn parse_id_ctrl(b: &[u8]) -> Option<IdCtrl> {
    if b.len() < NVME_IDENTIFY_LEN {
        return None;
    }
    Some(IdCtrl {
        vwc: b[525],
        awupf: u16::from_le_bytes([b[528], b[529]]),
        cmic: b[76],
        mdts: b[77],
        model: ascii(&b[24..64]),
        firmware: ascii(&b[64..72]),
    })
}

/// Identify Namespace fields the probe uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdNs {
    /// Byte 24: bit 1 NSABP.
    pub nsfeat: u8,
    /// Bytes 37:36.
    pub nawupf: u16,
    /// Bytes 43:42 (an LBA, not 0-based).
    pub nabo: u16,
    /// Bytes 45:44.
    pub nabspf: u16,
    /// Bytes of the LBA format in use, 0 if the format index is out of range.
    pub lba_bytes: u32,
}

/// Parses a 4096-byte Identify Namespace structure.
pub(crate) fn parse_id_ns(b: &[u8]) -> Option<IdNs> {
    if b.len() < NVME_IDENTIFY_LEN {
        return None;
    }
    let nlbaf = usize::from(b[25]);
    let flbas = b[26];
    let index = usize::from(flbas & 0xF) | (usize::from((flbas >> 5) & 0x3) << 4);
    let lba_bytes = if index <= nlbaf && index < 64 {
        let lbads = b[128 + 4 * index + 2];
        // NVMe LBA sizes are 2^9 (512 B) and up; anything else is unknown.
        if (9..32).contains(&lbads) {
            1u32 << lbads
        } else {
            0
        }
    } else {
        0
    };
    Some(IdNs {
        nsfeat: b[24],
        nawupf: u16::from_le_bytes([b[36], b[37]]),
        nabo: u16::from_le_bytes([b[42], b[43]]),
        nabspf: u16::from_le_bytes([b[44], b[45]]),
        lba_bytes,
    })
}

/// The Critical Warning byte of a 512-byte SMART / Health log.
pub(crate) fn parse_smart(b: &[u8]) -> Option<u8> {
    if b.len() < NVME_SMART_LEN {
        return None;
    }
    Some(b[0])
}

fn ascii(b: &[u8]) -> Option<String> {
    let s: String = b
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| {
            if c.is_ascii_graphic() || c == b' ' {
                char::from(c)
            } else {
                '?'
            }
        })
        .collect();
    clean(&s)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn test_classify_dm_by_uuid_and_name() {
        assert_eq!(
            classify_dm("luks-x", "CRYPT-LUKS2-abc-luks-x"),
            Some(StackLayer::Crypt)
        );
        assert_eq!(classify_dm("vg-lv", "LVM-abcdef"), Some(StackLayer::Linear));
        assert_eq!(
            classify_dm("vg-pool-tpool", "LVM-abcdef-tpool"),
            Some(StackLayer::Thin)
        );
        assert_eq!(
            classify_dm("vg-pool_tmeta", "LVM-abcdef-tmeta"),
            Some(StackLayer::Thin)
        );
        assert_eq!(
            classify_dm("vg-snap-cow", "LVM-abcdef-cow"),
            Some(StackLayer::Thin)
        );
        assert_eq!(
            classify_dm("vg-lv_cdata", "LVM-abcdef-cdata"),
            Some(StackLayer::WriteBackCache)
        );
        assert_eq!(
            classify_dm("vg-lv_wcorig", "LVM-abcdef"),
            Some(StackLayer::WriteBackCache)
        );
        assert_eq!(
            classify_dm("mpatha", "mpath-3600"),
            Some(StackLayer::Linear)
        );
        assert_eq!(
            classify_dm("mpatha1", "part1-mpath-3600"),
            Some(StackLayer::Linear)
        );
        assert_eq!(classify_dm("vdo0", "VDO-abc"), Some(StackLayer::Dedupe));
        for (name, uuid) in [
            ("vg-vpool0-vpool", "LVM-abcdef-vpool"),
            ("vg-vpool0_vdata", "LVM-abcdef"),
        ] {
            assert_eq!(classify_dm(name, uuid), Some(StackLayer::Dedupe), "{name}");
        }
        // An integrity journal is held in memory until a flush.
        for uuid in ["CRYPT-INTEGRITY-a", "CRYPT-SUBDEV-0123-a_dif"] {
            let layer = classify_dm("a", uuid);
            assert_eq!(layer, Some(StackLayer::WriteBackCache), "{uuid}");
        }
        // An LVM RAID member: with parity or without is not known.
        for name in ["vg-lv_rimage_0", "vg-lv_rmeta_1"] {
            assert_eq!(classify_dm(name, "LVM-abcdef"), None, "{name}");
        }
        assert_eq!(classify_dm("mystery", ""), None);
        assert_eq!(classify_dm("", "garbage\u{0}\u{FFFD}"), None);
    }

    #[test]
    fn test_classify_md_levels_and_policies() {
        let c = classify_md("raid1", None, None);
        assert_eq!(
            (c.layer, c.write_behind, c.uncertain),
            (Some(StackLayer::Mirror), false, false)
        );
        let c = classify_md("raid1\n", Some("bitmap"), Some("64"));
        assert!(c.write_behind);
        let c = classify_md("raid5", Some("ppl"), None);
        assert_eq!(c.layer, Some(StackLayer::ParityProtected));
        let c = classify_md("raid6", Some("journal\n"), Some("x"));
        assert_eq!(c.layer, Some(StackLayer::ParityProtected));
        assert!(!c.write_behind);
        let c = classify_md("raid5", Some("resync"), None);
        assert_eq!(c.layer, Some(StackLayer::ParityUnprotected));
        assert!(!c.uncertain);
        let c = classify_md("raid4", None, None);
        assert_eq!(c.layer, Some(StackLayer::ParityUnprotected));
        assert!(c.uncertain);
        let c = classify_md("linear", None, None);
        assert_eq!(c.layer, Some(StackLayer::Linear));
        let c = classify_md("multipath", None, None);
        assert_eq!(c.layer, None);
        assert!(c.uncertain);
        assert!(classify_md("", None, None).uncertain);
    }

    /// A sysfs tree: `(path, contents)`, a path ending in `/` a directory.
    pub(crate) fn sysfs(tag: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("sio-walk-{tag}-{}", std::process::id()));
        let _gone = fs::remove_dir_all(&root);
        for (path, text) in files {
            let at = root.join(path);
            if path.ends_with('/') {
                fs::create_dir_all(&at).unwrap();
                continue;
            }
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(&at, text).unwrap();
        }
        root
    }

    pub(crate) fn link(root: &Path, from: &str, to: &str) {
        let at = root.join(from);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(root.join(to), at).unwrap();
    }

    fn names(w: &StackWalk) -> Vec<String> {
        w.leaves
            .iter()
            .map(|l| l.node.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    /// Every member of an array is a leaf, each with its own facts.
    #[test]
    fn test_walk_lists_every_member() {
        let root = sysfs(
            "members",
            &[
                ("md0/md/level", "raid1"),
                ("sda/slaves/", ""),
                ("sda/size", "1875385008"),
                ("sda/queue/write_cache", "write through"),
                ("sdb/slaves/", ""),
                ("sdb/queue/write_cache", "write back"),
            ],
        );
        link(&root, "md0/slaves/sda", "sda");
        link(&root, "md0/slaves/sdb", "sdb");
        let w = walk_at(root.join("md0"));
        assert_eq!(names(&w), ["sda", "sdb"]);
        assert_eq!(w.layers, [StackLayer::Mirror]);
        assert!(!w.uncertain);
        let modes: Vec<OsCacheMode> = w
            .leaves
            .iter()
            .map(|l| leaf_facts(&l.node).cache_mode)
            .collect();
        assert_eq!(modes, [OsCacheMode::WriteThrough, OsCacheMode::WriteBack]);
        // `size` counts 512-byte sectors; a disk without one is unknown.
        let sizes: Vec<Option<u64>> = w
            .leaves
            .iter()
            .map(|l| leaf_facts(&l.node).capacity)
            .collect();
        assert_eq!(sizes, [Some(960_197_124_096), None]);
        let _gone = fs::remove_dir_all(&root);
    }

    /// A flush is dropped at the first queue that takes none: a disk under a
    /// volume set up while it had no cache, on any of the paths to it.
    #[test]
    fn test_walk_follows_flushes_down() {
        let root = sysfs(
            "flushes",
            &[
                ("dm-0/dm/uuid", "CRYPT-LUKS2-a"),
                ("dm-0/queue/write_cache", "write back"),
                ("dm-1/dm/uuid", "LVM-a"),
                ("dm-1/queue/write_cache", "write through"),
                ("dm-2/dm/uuid", "LVM-b"),
                ("dm-2/queue/write_cache", "write back"),
                ("dm-3/dm/uuid", "LVM-c"),
                ("sda/queue/write_cache", "write back"),
                ("sdb/queue/write_cache", "write back"),
            ],
        );
        for (from, to) in [
            ("dm-0/slaves/dm-2", "dm-2"),
            ("dm-0/slaves/dm-1", "dm-1"),
            ("dm-1/slaves/sda", "sda"),
            ("dm-2/slaves/sda", "sda"),
            ("dm-2/slaves/sdb", "sdb"),
            ("dm-3/slaves/sdb", "sdb"),
        ] {
            link(&root, from, to);
        }
        let above = |node: &str| {
            let w = walk_at(root.join(node));
            let mut v: Vec<_> = names(&w)
                .into_iter()
                .zip(w.leaves.iter().map(|l| l.above))
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0));
            (w.top, v)
        };
        let (wb, wt, unknown) = (
            OsCacheMode::WriteBack,
            OsCacheMode::WriteThrough,
            OsCacheMode::Unknown,
        );
        let at = |n: &str, m| (n.to_owned(), m);
        assert_eq!(above("sda"), (None, vec![at("sda", wb)]));
        assert_eq!(above("dm-1"), (Some(wt), vec![at("sda", wt)]));
        assert_eq!(
            above("dm-2"),
            (Some(wb), vec![at("sda", wb), at("sdb", wb)])
        );
        assert_eq!(
            above("dm-0"),
            (Some(wb), vec![at("sda", wt), at("sdb", wb)])
        );
        assert_eq!(above("dm-3"), (Some(unknown), vec![at("sdb", unknown)]));
        // Dropped two devices up.
        link(&root, "dm-5/slaves/dm-2", "dm-2");
        fs::create_dir_all(root.join("dm-5/queue")).unwrap();
        fs::write(root.join("dm-5/queue/write_cache"), "write through").unwrap();
        assert_eq!(
            above("dm-5"),
            (Some(wt), vec![at("sda", wt), at("sdb", wt)])
        );
        // The other way round: the path that drops them is walked last.
        link(&root, "dm-4/slaves/a", "dm-2");
        link(&root, "dm-4/slaves/b", "dm-1");
        fs::create_dir_all(root.join("dm-4/queue")).unwrap();
        fs::write(root.join("dm-4/queue/write_cache"), "write back").unwrap();
        assert_eq!(
            above("dm-4"),
            (Some(wb), vec![at("sda", wt), at("sdb", wb)])
        );
        let _gone = fs::remove_dir_all(&root);
    }

    /// A layer that may hold writes itself, under a queue that drops
    /// flushes: said, wherever the queue is; the windows a pool is built
    /// from hold nothing.
    #[test]
    fn test_walk_says_when_a_flush_stops_above_what_holds_writes() {
        let root = sysfs("stopped", &[("sda/queue/write_cache", "write through")]);
        for (holder, name, uuid, stops) in [
            ("dm-9", "a", "CRYPT-INTEGRITY-a", true),
            ("dm-9", "a", "strange", true),
            ("dm-9", "vg-p-tpool", "LVM-a-tpool", true),
            ("dm-9", "vg-v-vpool", "LVM-a-vpool", true),
            ("dm-9", "vg-p_tdata", "LVM-a-tdata", false),
            ("dm-9", "vg-v_vdata", "LVM-a", false),
            ("dm-9", "vg-r_rimage_0", "LVM-a", false),
            ("dm-9", "vg-lv", "LVM-a", false),
        ] {
            for (top, own) in [("back", "through"), ("through", "back"), ("back", "back")] {
                for (path, text) in [
                    ("dm-8/dm/uuid", "LVM-b"),
                    ("dm-8/queue/write_cache", &*format!("write {top}")),
                    (&*format!("{holder}/dm/uuid"), uuid),
                    (&*format!("{holder}/dm/name"), name),
                    (
                        &*format!("{holder}/queue/write_cache"),
                        &*format!("write {own}"),
                    ),
                ] {
                    fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                    fs::write(root.join(path), text).unwrap();
                }
                if !root.join("dm-8/slaves").exists() {
                    link(&root, "dm-8/slaves/x", holder);
                    link(&root, &format!("{holder}/slaves/x"), "sda");
                }
                let w = walk_at(root.join("dm-8"));
                let want = stops && (top, own) != ("back", "back");
                assert_eq!(w.stopped, want, "{name} {uuid}: {top} over {own}");
                assert_eq!(w.top().is_none(), want);
            }
        }
        let _gone = fs::remove_dir_all(&root);
    }

    /// A device built from others by a driver the walk does not know is of
    /// unknown kind, and one that replicates over a network is judged as
    /// such.
    #[test]
    fn test_walk_does_not_pass_through_an_unknown_driver() {
        let root = sysfs("driver", &[("sda/slaves/", "")]);
        link(&root, "drbd0/slaves/sda", "sda");
        link(&root, "odd0/slaves/sda", "sda");
        let w = walk_at(root.join("odd0"));
        assert_eq!((names(&w), w.uncertain), (vec!["sda".to_owned()], true));
        let w = walk_at(root.join("drbd0"));
        assert!(w.uncertain);
        assert_eq!(names(&w), ["drbd0", "sda"]);
        assert_eq!(leaf_facts(&w.leaves[0].node).bus, Bus::Remote);
        let _gone = fs::remove_dir_all(&root);
    }

    /// A disk the walk does not reach is told apart from a layer it does not
    /// know, and a large array is followed whole.
    #[test]
    fn test_walk_reaches_every_disk_or_says_so() {
        let root = sysfs(
            "many",
            &[("md0/md/level", "raid10"), ("md1/md/level", "raid10")],
        );
        for i in 0..200 {
            fs::create_dir_all(root.join(format!("sd{i}/slaves"))).unwrap();
            link(&root, &format!("md0/slaves/sd{i}"), &format!("sd{i}"));
        }
        for i in 0..=MAX_SLAVES {
            link(&root, &format!("md1/slaves/{i}"), "sd0");
        }
        let w = walk_at(root.join("md0"));
        assert_eq!((w.leaves.len(), w.unseen, w.uncertain), (200, false, false));
        assert!(walk_at(root.join("md1")).unseen);
        // Deeper than the walk goes.
        for i in 0..=MAX_DEPTH {
            link(&root, &format!("d{i}/slaves/n"), &format!("d{}", i + 1));
        }
        fs::create_dir_all(root.join(format!("d{}", MAX_DEPTH + 1))).unwrap();
        let w = walk_at(root.join("d0"));
        assert!(w.unseen && w.leaves.is_empty());
        assert!(!walk_at(root.join("d1")).unseen);
        let _gone = fs::remove_dir_all(&root);
    }

    /// An array or mapped device whose members are not listed or whose kind
    /// cannot be read, a member that leads nowhere, and a bcache: the walk
    /// says what it does not know.
    #[test]
    fn test_walk_is_uncertain_about_what_it_cannot_see() {
        let root = sysfs(
            "unseen",
            &[
                ("md0/md/level", "raid1"),
                ("md0/slaves/", ""),
                ("dm-0/dm/uuid", "LVM-abc"),
                ("dm-0/dm/name", "vg-lv"),
                ("dm-1/dm/uuid", "LVM-abc"),
                ("dm-1/dm/name", "vg-lv2"),
                ("bcache0/bcache/", ""),
                ("bcache0/slaves/", ""),
                ("bcache1/bcache/cache_mode", "[writethrough] writeback"),
                ("bcache1/slaves/", ""),
                ("bcache2/bcache/cache_mode", "writethrough [writeback]"),
                ("bcache2/slaves/", ""),
                ("sda/slaves/", ""),
                ("sdb/queue/", ""),
                ("dm-2/dm/", ""),
                ("dm-3/dm/uuid", "LVM-abc"),
                ("dm-3/dm/name", "vg-lv_rimage_0"),
                ("md1/md/", ""),
                ("md2/md/level", "raid1"),
                ("md2/md/bitmap/backlog/", ""),
            ],
        );
        link(&root, "dm-1/slaves/gone", "nowhere");
        for n in ["dm-2", "dm-3", "md1", "md2"] {
            link(&root, &format!("{n}/slaves/sda"), "sda");
        }
        for (node, uncertain, unseen) in [
            ("md0", false, true),
            ("dm-0", false, true),
            ("dm-1", false, true),
            ("dm-2", true, false),
            ("dm-3", false, false),
            ("md1", true, false),
            ("md2", true, false),
            ("bcache0", true, false),
            ("bcache1", true, false),
            ("bcache2", false, false),
            ("sda", false, false),
            ("sdb", false, false),
        ] {
            let w = walk_at(root.join(node));
            assert_eq!((w.uncertain, w.unseen), (uncertain, unseen), "{node}");
            assert_eq!(w.level_unknown, node == "dm-3", "{node}");
        }
        let w = walk_at(root.join("bcache2"));
        assert_eq!(w.layers, [StackLayer::WriteBackCache]);
        let _gone = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_sysfs_scalars_are_garbage_tolerant() {
        assert_eq!(parse_cache_mode("write back\n"), OsCacheMode::WriteBack);
        assert_eq!(parse_cache_mode("write through"), OsCacheMode::WriteThrough);
        assert_eq!(parse_cache_mode("writeback"), OsCacheMode::Unknown);
        assert_eq!(parse_cache_mode(""), OsCacheMode::Unknown);
        assert_eq!(parse_flag01("1\n"), Tri::Yes);
        assert_eq!(parse_flag01("0"), Tri::No);
        assert_eq!(parse_flag01("yes"), Tri::Unknown);
        assert_eq!(parse_u32(" 512 "), Some(512));
        assert_eq!(parse_u32("-1"), None);
        assert_eq!(parse_u32("99999999999"), None);
        assert_eq!(parse_u32("4k"), None);
        assert_eq!(sectors_kb_to_bytes("1280"), Some(1280 * 1024));
        assert_eq!(sectors_kb_to_bytes("4294967295"), Some(u32::MAX));
        assert_eq!(parse_numa("0"), Some(0));
        assert_eq!(parse_numa("-1"), None);
        assert_eq!(parse_numa("70000"), None);
        assert_eq!(parse_numa("abc"), None);
        assert_eq!(clean("  Virtual Disk    "), Some("Virtual Disk".to_owned()));
        assert_eq!(clean("\u{0}\u{1}\t"), None);
        assert_eq!(clean(&"x".repeat(1000)).map(|s| s.len()), Some(STRING_MAX));
    }

    #[test]
    fn test_bus_classification() {
        assert_eq!(
            bus_for(
                "nvme0n1",
                "/sys/devices/pci0000:00/0000:00:1d.0/nvme/nvme0/nvme0n1",
                &["pcie"],
                None,
                None
            ),
            Bus::Nvme
        );
        assert_eq!(
            bus_for(
                "sdd",
                "/sys/devices/LNXSYSTM:00/.../0:0:0:3/block/sdd",
                &[],
                Some("Msft"),
                Some("Virtual Disk")
            ),
            Bus::Virtual
        );
        assert_eq!(
            bus_for(
                "sda",
                "/sys/devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host4/target4:0:0/4:0:0:0/block/sda",
                &[],
                Some("SanDisk"),
                Some("Extreme")
            ),
            Bus::Usb
        );
        assert_eq!(
            bus_for(
                "sda",
                "/sys/devices/pci0000:00/0000:00:17.0/ata1/host0/target0:0:0/0:0:0:0/block/sda",
                &[],
                Some("ATA"),
                Some("Samsung SSD")
            ),
            Bus::Sata
        );
        assert_eq!(
            bus_for(
                "sdb",
                "/sys/devices/pci0000:00/0000:03:00.0/host0/target0:2:0/0:2:0:0/block/sdb",
                &[],
                Some("DELL"),
                Some("PERC")
            ),
            Bus::Scsi
        );
        assert_eq!(
            bus_for(
                "vda",
                "/sys/devices/pci0000:00/0000:00:04.0/virtio1/block/vda",
                &[],
                None,
                None
            ),
            Bus::Virtual
        );
        assert_eq!(
            bus_for("xvda", "/sys/devices/vbd-51712/block/xvda", &[], None, None),
            Bus::Virtual
        );
        assert_eq!(
            bus_for("ram0", "/sys/devices/virtual/block/ram0", &[], None, None),
            Bus::Ram
        );
        assert_eq!(
            bus_for("zram0", "/sys/devices/virtual/block/zram0", &[], None, None),
            Bus::Ram
        );
        assert_eq!(
            bus_for(
                "mmcblk0",
                "/sys/devices/platform/mmc/mmcblk0",
                &[],
                None,
                None
            ),
            Bus::Unknown
        );
    }

    /// NVMe is local only over known-local transports, on every controller;
    /// an iSCSI session or a Fibre Channel remote port makes a SCSI disk
    /// remote.
    #[test]
    fn test_remote_targets_are_classed_remote() {
        let ns = "/sys/devices/virtual/nvme-fabrics/ctl/nvme1/nvme1n1";
        for (transports, bus) in [
            (&["pcie"][..], Bus::Nvme),
            (&["apple-nvme"], Bus::Nvme),
            (&["pcie", "pcie"], Bus::Nvme),
            (&["tcp"], Bus::Remote),
            (&["rdma"], Bus::Remote),
            (&["fc"], Bus::Remote),
            (&["loop"], Bus::Remote),
            (&["pcie", "tcp"], Bus::Remote),
            (&[], Bus::Unknown),
        ] {
            assert_eq!(
                bus_for("nvme1n1", ns, transports, None, None),
                bus,
                "{transports:?}"
            );
        }
        assert_eq!(
            bus_for(
                "sdb",
                "/sys/devices/platform/host3/session1/target3:0:0/3:0:0:0/block/sdb",
                &[],
                Some("LIO-ORG"),
                Some("disk0")
            ),
            Bus::Remote
        );
        assert_eq!(
            bus_for(
                "sdc",
                "/sys/devices/pci0000:00/0000:00:03.0/0000:05:00.0/host5/rport-5:0-2/target5:0:0/5:0:0:1/block/sdc",
                &[],
                Some("NETAPP"),
                Some("LUN C-Mode")
            ),
            Bus::Remote
        );
        // Neither a word containing "session" nor a SAS port is a session.
        assert_eq!(
            bus_for(
                "sdd",
                "/sys/devices/pci0000:00/0000:00:1f.0/host0/port-0:0/end_device-0:0/target0:0:0/0:0:0:0/sessions/block/sdd",
                &[],
                Some("SEAGATE"),
                Some("ST4000NM")
            ),
            Bus::Scsi
        );
    }

    /// Network block devices and remote SCSI host drivers are remote; local
    /// HBAs, virtual SCSI and RAID drivers are not.
    #[test]
    fn test_network_block_devices_and_remote_scsi_hosts() {
        for name in [
            "nbd0",
            "rbd3",
            "rnbd1",
            "drbd0",
            "etherd!e0.1",
            "ublkb0",
            "dasda",
            "scinia",
            "pxd1",
        ] {
            let path = format!("/sys/devices/virtual/block/{name}");
            assert_eq!(bus_for(name, &path, &[], None, None), Bus::Remote, "{name}");
        }
        assert_eq!(
            bus_for(
                "nullb0",
                "/sys/devices/virtual/block/nullb0",
                &[],
                None,
                None
            ),
            Bus::Ram
        );
        for d in [
            "ib_srp",
            "iscsi_tcp",
            "iscsi_iser",
            "qla4xxx",
            "lpfc",
            "qla2xxx",
            "fcoe",
            "csiostor",
            "ibmvfc",
        ] {
            assert!(remote_scsi_driver(d), "{d}");
        }
        for d in [
            "ahci",
            "mpt3sas",
            "megaraid_sas",
            "virtio_scsi",
            "storvsc",
            "usb-storage",
            "",
        ] {
            assert!(!remote_scsi_driver(d), "{d}");
        }
    }

    /// Admin data counts only for a namespace known to be local.
    #[test]
    fn test_nvme_admin_data_only_for_a_local_namespace() {
        let leaf = |name: &str, bus| LeafFacts {
            name: name.to_owned(),
            bus,
            ..LeafFacts::default()
        };
        assert!(local_nvme(&leaf("nvme0n1", Bus::Nvme)));
        assert!(!local_nvme(&leaf("nvme0n1", Bus::Remote)));
        assert!(!local_nvme(&leaf("nvme0n1", Bus::Unknown)));
        assert!(!local_nvme(&leaf("sda", Bus::Nvme)));
    }

    /// A namespace's controllers: the controller itself, or every
    /// controller a multipath subsystem links to (not its namespaces).
    #[test]
    fn test_nvme_controllers_of_a_namespace() {
        let root = std::env::temp_dir().join(format!("sio-nvme-ctrls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let subsys = root.join("nvme-subsys0");
        for d in [
            "nvme3",
            "nvme-subsys0/nvme1",
            "nvme-subsys0/nvme0",
            "nvme-subsys0/nvme0n1",
            "virtio1/nvme9",
        ] {
            assert!(fs::create_dir_all(root.join(d)).is_ok());
        }
        assert_eq!(
            nvme_controllers(&root.join("nvme3")),
            vec![root.join("nvme3")]
        );
        assert_eq!(
            nvme_controllers(&subsys),
            vec![subsys.join("nvme0"), subsys.join("nvme1")]
        );
        // Only a subsystem is searched for controllers.
        assert!(nvme_controllers(&root.join("virtio1")).is_empty());
        assert!(nvme_controllers(&root.join("missing")).is_empty());
        // Transports: every controller's, or none while one is unreadable.
        let ctrls = nvme_controllers(&subsys);
        assert!(fs::write(subsys.join("nvme0/transport"), "tcp\n").is_ok());
        assert!(controller_transports(&ctrls).is_empty());
        assert!(fs::write(subsys.join("nvme1/transport"), "pcie\n").is_ok());
        assert_eq!(controller_transports(&ctrls), ["tcp", "pcie"]);
        assert!(controller_transports(&[]).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    fn id_ctrl_bytes() -> Vec<u8> {
        let mut b = vec![0u8; NVME_IDENTIFY_LEN];
        b[24..24 + 11].copy_from_slice(b"Samsung 990");
        for x in &mut b[35..64] {
            *x = b' ';
        }
        b[64..72].copy_from_slice(b"4B2QJXD7");
        b[76] = 0x02;
        b[77] = 7;
        b[525] = 0x07;
        b[528] = 0x03;
        b[529] = 0x00;
        b
    }

    #[test]
    fn test_parse_id_ctrl() {
        let c = parse_id_ctrl(&id_ctrl_bytes()).unwrap_or_else(|| panic!("parse"));
        assert_eq!(c.vwc, 7);
        assert_eq!(c.awupf, 3);
        assert_eq!(c.cmic, 2);
        assert_eq!(c.mdts, 7);
        assert_eq!(c.model.as_deref(), Some("Samsung 990"));
        assert_eq!(c.firmware.as_deref(), Some("4B2QJXD7"));
        assert!(parse_id_ctrl(&[0u8; 4095]).is_none());
        assert!(parse_id_ctrl(&[]).is_none());
        let garbage = vec![0xFFu8; NVME_IDENTIFY_LEN];
        let c = parse_id_ctrl(&garbage).unwrap_or_else(|| panic!("parse"));
        assert_eq!(c.awupf, 0xFFFF);
        assert_eq!(
            c.model.as_deref(),
            Some("????????????????????????????????????????")
        );
    }

    #[test]
    fn test_parse_id_ns() {
        let mut b = vec![0u8; NVME_IDENTIFY_LEN];
        b[24] = 0x02;
        b[25] = 1;
        b[26] = 1;
        b[36] = 0x07;
        b[42] = 0x08;
        b[44] = 0x1F;
        b[128 + 2] = 9;
        b[132 + 2] = 12;
        let n = parse_id_ns(&b).unwrap_or_else(|| panic!("parse"));
        assert_eq!(n.nsfeat & 2, 2);
        assert_eq!((n.nawupf, n.nabo, n.nabspf), (7, 8, 0x1F));
        assert_eq!(n.lba_bytes, 4096);
        b[26] = 0;
        assert_eq!(parse_id_ns(&b).map(|n| n.lba_bytes), Some(512));
        // Format index beyond NLBAF, or an absurd LBADS, gives 0 bytes.
        b[26] = 5;
        assert_eq!(parse_id_ns(&b).map(|n| n.lba_bytes), Some(0));
        b[26] = 0;
        b[128 + 2] = 63;
        assert_eq!(parse_id_ns(&b).map(|n| n.lba_bytes), Some(0));
        // NVMe LBA sizes start at 512 B: a smaller LBADS is unknown, not a
        // tiny block (it agrees with the Windows parser).
        for lbads in [0, 1, 8] {
            b[128 + 2] = lbads;
            assert_eq!(
                parse_id_ns(&b).map(|n| n.lba_bytes),
                Some(0),
                "lbads {lbads}"
            );
        }
        assert!(parse_id_ns(&b[..100]).is_none());
        assert!(parse_smart(&[0x10; NVME_SMART_LEN]).is_some_and(|cw| cw & 0x10 != 0));
        assert!(parse_smart(&[0; 511]).is_none());
        for cw in 0..=u8::MAX {
            let mut log = [0xFF; NVME_SMART_LEN];
            log[0] = cw;
            let want = if cw & 0x10 == 0 { Tri::No } else { Tri::Yes };
            assert_eq!(backup_failed_in(&log), want, "{cw:#x}");
            assert_eq!(backup_failed_in(&log[..511]), Tri::Unknown);
        }
    }
}
