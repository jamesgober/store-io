//! What the disks under a store report, joined into the one set of device
//! facts the class is decided from.
//!
//! A store on an array (md, a logical volume over several disks) keeps
//! acknowledged writes on every member, so the array is as durable as its
//! weakest member: the facts of the member the class decision would trust
//! least stand for all of them, and a fact of another member can only
//! weaken them.

use store_io_core::class::{Missing, MissingSet};
use store_io_core::evidence::{AtomicFields, Bus, DeviceFacts, OsCacheMode, Privilege, Tri};

use super::block::{LeafFacts, NvmeFacts};

/// What one leaf disk reported.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    /// Its device facts (identity, members and the internal flag unset: the
    /// probe fills those for the store as a whole).
    pub device: DeviceFacts,
    /// What could not be read of it.
    pub missing: MissingSet,
    /// `Full` when its health log could be read.
    pub privilege: Privilege,
}

/// What a flush meets on its way to a disk: `own` is the disk's queue,
/// `above` what the devices over it hand down ([`super::block::Leaf`]),
/// `top` the queue the file system's flushes enter when that is not the
/// disk's own ([`super::block::StackWalk::top`]).
///
/// A flush the devices above drop never reaches the disk, whatever its own
/// queue says. And where the disk needs none (no volatile cache, a backup
/// not known to have failed), one that reaches the volume's driver has
/// reached all that may hold a write.
fn path_mode(
    own: OsCacheMode,
    above: OsCacheMode,
    top: Option<OsCacheMode>,
    nv: &NvmeFacts,
) -> OsCacheMode {
    match own {
        OsCacheMode::WriteBack => above,
        OsCacheMode::WriteThrough
            if top == Some(OsCacheMode::WriteBack)
                && nv.cache_present == Tri::No
                && nv.backup_failed != Tri::Yes =>
        {
            OsCacheMode::WriteBack
        }
        own => own,
    }
}

impl Member {
    /// A disk that is part of the store and was not reached: nothing is
    /// known of it.
    pub(crate) fn unseen() -> Self {
        let mut missing = NvmeFacts::default().missing;
        for m in [
            Missing::Stack,
            Missing::OsCacheMode,
            Missing::Identify,
            Missing::Smart,
            Missing::CachePresence,
            Missing::CacheEnabled,
            Missing::AtomicFields,
        ] {
            missing.insert(m);
        }
        Self {
            device: DeviceFacts::default(),
            missing,
            privilege: Privilege::Unprivileged,
        }
    }

    /// The facts of one leaf: its queue attributes, what the devices above
    /// it do with flushes (`above`, `top`), and NVMe's own answers.
    #[allow(clippy::field_reassign_with_default)]
    pub(crate) fn new(
        leaf: &LeafFacts,
        above: OsCacheMode,
        top: Option<OsCacheMode>,
        nv: NvmeFacts,
    ) -> Self {
        let cache_mode = path_mode(leaf.cache_mode, above, top, &nv);
        let mut missing = nv.missing;
        // Unread, on the disk or on a device above it.
        if !leaf.cache_mode_read || above == OsCacheMode::Unknown {
            missing.insert(Missing::OsCacheMode);
        }
        // SCSI reports vendor and model separately ("Msft" + "Virtual Disk").
        let model = match (&leaf.vendor, &leaf.model) {
            (Some(v), Some(m)) if !m.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) => {
                Some(format!("{v} {m}"))
            }
            (Some(v), None) => Some(v.clone()),
            (_, m) => m.clone(),
        };
        let mut d = DeviceFacts::default();
        d.model = nv.model.or(model);
        d.firmware = nv.firmware.or_else(|| leaf.firmware.clone());
        d.bus = leaf.bus;
        d.cache_present = nv.cache_present;
        d.cache_enabled = nv.cache_enabled;
        d.os_cache_mode = cache_mode;
        d.os_flush_supported = match cache_mode {
            OsCacheMode::WriteBack => Tri::Yes,
            OsCacheMode::WriteThrough => Tri::No,
            _ => Tri::Unknown,
        };
        d.backup_failed = nv.backup_failed;
        d.fua_supported = leaf.fua;
        d.capacity = leaf.capacity;
        d.logical_block = leaf.logical;
        d.physical_block = leaf.physical;
        d.optimal_write = leaf.io_min;
        d.max_transfer = leaf.max_transfer;
        d.atomic = nv.atomic;
        d.numa_node = leaf.numa;
        d.multi_controller = nv.multi_controller;
        Self {
            device: d,
            missing,
            privilege: nv.privilege,
        }
    }
}

/// How far the class decision trusts a member's cache facts, lowest first:
/// the order in which `store_io_core::decide` would class a disk with them
/// (tested against it over every combination).
fn standing(d: &DeviceFacts) -> u8 {
    match (d.cache_present, d.os_cache_mode) {
        // Its backup is gone, and its flushes may do nothing: refused.
        (Tri::No | Tri::Unknown, OsCacheMode::WriteBack) if d.backup_failed == Tri::Yes => 2,
        (Tri::No, OsCacheMode::WriteThrough) if d.backup_failed == Tri::Yes => 0,
        (Tri::No, _) if d.backup_failed == Tri::Yes => 2,
        // No volatile cache: power-safe if its health allows.
        (Tri::No, OsCacheMode::WriteBack) => 6,
        (Tri::No, _) => 5,
        // Flushes reach its cache, or what may be one: the known cache
        // stands for both, so that another member's failed backup is not
        // taken for one of a drive that may have none.
        (Tri::Unknown, OsCacheMode::WriteBack) => 4,
        (Tri::Yes, OsCacheMode::WriteBack) => 3,
        // The kernel sends no flush: to a cache known to be off, or that
        // may not be there.
        (Tri::Yes, OsCacheMode::WriteThrough) if d.cache_enabled != Tri::No => 0,
        (Tri::Unknown, OsCacheMode::WriteThrough) => 1,
        (_, _) => 2,
    }
}

/// A bus the decision refuses outranks one it does not; one not known here
/// stands between them, so it hides neither.
fn bus_standing(b: Bus) -> u8 {
    match b {
        Bus::Ram => 0,
        Bus::Usb | Bus::Virtual | Bus::Remote => 1,
        Bus::Nvme | Bus::Sata | Bus::Scsi | Bus::Unknown => 3,
        _ => 2,
    }
}

/// `Yes` if either is, else `Unknown` if either is, else `No`.
fn any(a: Tri, b: Tri) -> Tri {
    match (a, b) {
        (Tri::Yes, _) | (_, Tri::Yes) => Tri::Yes,
        (Tri::Unknown, _) | (_, Tri::Unknown) => Tri::Unknown,
        (Tri::No, Tri::No) => Tri::No,
    }
}

/// `No` if either is, else `Unknown` if either is, else `Yes`.
fn all(a: Tri, b: Tri) -> Tri {
    match (a, b) {
        (Tri::No, _) | (_, Tri::No) => Tri::No,
        (Tri::Unknown, _) | (_, Tri::Unknown) => Tri::Unknown,
        (Tri::Yes, Tri::Yes) => Tri::Yes,
    }
}

/// The two members as one device: the weaker one's facts, weakened by the
/// other's.
fn join(a: Member, b: Member) -> Member {
    let missing = a.missing.union(b.missing);
    let full = a.privilege == Privilege::Full && b.privilege == Privilege::Full;
    let numa_node = a.device.numa_node;
    let (mut d, o) = if standing(&b.device) < standing(&a.device) {
        (b.device, a.device)
    } else {
        (a.device, b.device)
    };
    if bus_standing(o.bus) < bus_standing(d.bus) {
        d.bus = o.bus;
    }
    // Two models are not one: a certificate is for one of them.
    let same_model = d.model == o.model;
    if !same_model {
        d.model = None;
    }
    if !same_model || d.firmware != o.firmware {
        d.firmware = None;
    }
    d.backup_failed = any(d.backup_failed, o.backup_failed);
    d.fua_supported = all(d.fua_supported, o.fua_supported);
    if d.capacity != o.capacity {
        d.capacity = None;
    }
    d.logical_block = d.logical_block.max(o.logical_block);
    d.physical_block = d.physical_block.max(o.physical_block);
    d.optimal_write = d.optimal_write.max(o.optimal_write);
    // 0 is unknown.
    d.max_transfer = match (d.max_transfer, o.max_transfer) {
        (0, n) | (n, 0) => n,
        (x, y) => x.min(y),
    };
    // One write may be split between members: no unit is promised whole.
    d.atomic = AtomicFields::default();
    d.multi_controller |= o.multi_controller;
    d.numa_node = numa_node;
    let mut out = Member {
        device: d,
        missing,
        privilege: if full {
            Privilege::Full
        } else {
            Privilege::Unprivileged
        },
    };
    out.missing.insert(Missing::AtomicFields);
    out
}

/// Every member as one device; `None` without members.
pub(crate) fn weakest(members: impl IntoIterator<Item = Member>) -> Option<Member> {
    members.into_iter().reduce(join)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::field_reassign_with_default)]
mod tests {
    use store_io_core::class::{CertId, DurabilityClass};
    use store_io_core::decide::{Trust, decide};
    use store_io_core::evidence::{Evidence, FsKind, PlatformKind};

    use super::*;

    const TRI: [Tri; 3] = [Tri::Yes, Tri::No, Tri::Unknown];
    const MODE: [OsCacheMode; 3] = [
        OsCacheMode::WriteBack,
        OsCacheMode::WriteThrough,
        OsCacheMode::Unknown,
    ];

    fn member(bus: Bus, present: Tri, enabled: Tri, mode: OsCacheMode, failed: Tri) -> Member {
        let mut device = DeviceFacts::default();
        device.bus = bus;
        device.cache_present = present;
        device.cache_enabled = enabled;
        device.os_cache_mode = mode;
        device.backup_failed = failed;
        Member {
            device,
            missing: MissingSet::new(),
            privilege: Privilege::Full,
        }
    }

    /// A flush dropped above a disk does not reach it; one that reaches the
    /// volume's driver is enough for a disk that needs none.
    #[test]
    fn test_the_path_decides_whether_a_flush_arrives() {
        let nv = |present, failed| {
            let mut f = NvmeFacts::default();
            f.cache_present = present;
            f.backup_failed = failed;
            f
        };
        let (wb, wt, unknown) = (MODE[0], MODE[1], MODE[2]);
        for above in MODE {
            for top in [None, Some(wb), Some(wt)] {
                for p in TRI {
                    assert_eq!(path_mode(wb, above, top, &nv(p, Tri::No)), above);
                }
                assert_eq!(
                    path_mode(unknown, above, top, &nv(Tri::No, Tri::No)),
                    unknown
                );
            }
        }
        for (present, failed, top, want) in [
            (Tri::No, Tri::No, Some(wb), wb),
            (Tri::No, Tri::Unknown, Some(wb), wb),
            (Tri::No, Tri::Yes, Some(wb), wt),
            (Tri::Yes, Tri::No, Some(wb), wt),
            (Tri::Unknown, Tri::No, Some(wb), wt),
            (Tri::No, Tri::No, Some(wt), wt),
            (Tri::No, Tri::No, Some(unknown), wt),
            (Tri::No, Tri::No, None, wt),
        ] {
            assert_eq!(path_mode(wt, wb, top, &nv(present, failed)), want);
        }
    }

    /// A disk that was not reached makes the store `Unverified`, however
    /// good the others are.
    #[test]
    fn test_an_unseen_member_is_unverified() {
        let good = member(
            Bus::Nvme,
            Tri::No,
            Tri::No,
            OsCacheMode::WriteThrough,
            Tri::No,
        );
        for pair in [[good.clone(), Member::unseen()], [Member::unseen(), good]] {
            let both = weakest(pair).unwrap();
            assert_eq!(class(&both, &Trust::default()), 1);
            assert!(both.missing.contains(Missing::Stack));
        }
    }

    /// Every combination of the facts the decision reads of a disk's cache.
    fn every() -> Vec<Member> {
        let mut v = Vec::new();
        for p in TRI {
            for e in TRI {
                for m in MODE {
                    for f in TRI {
                        v.push(member(Bus::Nvme, p, e, m, f));
                    }
                }
            }
        }
        v
    }

    /// The class of an ext4 store on `m`; higher is stronger.
    fn class(m: &Member, trust: &Trust) -> u8 {
        let mut ev = Evidence::unknown(PlatformKind::Linux);
        ev.fs.kind = FsKind::Ext4;
        ev.fs.cow = Tri::No;
        ev.fs.direct_io = Tri::Yes;
        ev.device = m.device.clone();
        ev.missing = m.missing;
        match decide(&ev, trust).class {
            DurabilityClass::Unsafe => 0,
            DurabilityClass::Unverified => 1,
            DurabilityClass::FlushRequired => 2,
            DurabilityClass::PowerSafe => 3,
            other => panic!("no rank for {other}"),
        }
    }

    /// Two disks are classed as the weaker of them alone, whichever comes
    /// first, and never above it whatever the caller trusts.
    #[test]
    fn test_an_array_is_classed_as_its_weakest_member() {
        let plain = Trust::default();
        let mut attested = Trust::default();
        attested.attestation = Some(CertId(2));
        let all = every();
        for a in &all {
            for b in &all {
                let both = weakest([a.clone(), b.clone()]).unwrap();
                let weaker = class(a, &plain).min(class(b, &plain));
                assert_eq!(class(&both, &plain), weaker, "{a:?} and {b:?}");
                let t = &attested;
                let weaker = class(a, t).min(class(b, t));
                assert!(class(&both, t) <= weaker, "{a:?} and {b:?}");
            }
        }
    }

    /// A member on a bus the decision refuses decides for the array.
    #[test]
    fn test_a_refused_bus_of_any_member_decides() {
        let good = member(
            Bus::Nvme,
            Tri::No,
            Tri::No,
            OsCacheMode::WriteThrough,
            Tri::No,
        );
        assert_eq!(class(&good, &Trust::default()), 3);
        for (bus, want) in [
            (Bus::Usb, 1),
            (Bus::Virtual, 1),
            (Bus::Remote, 1),
            (Bus::Ram, 0),
            (Bus::Sata, 3),
        ] {
            let other = member(bus, Tri::No, Tri::No, OsCacheMode::WriteThrough, Tri::No);
            for pair in [[good.clone(), other.clone()], [other, good.clone()]] {
                let both = weakest(pair).unwrap();
                assert_eq!(class(&both, &Trust::default()), want, "{bus:?}");
            }
        }
    }

    /// The rest of the join: sizes any member can take, nothing atomic, and
    /// what one member could not tell is missing of the whole.
    #[test]
    fn test_the_other_facts_hold_for_every_member() {
        let mut a = member(
            Bus::Nvme,
            Tri::No,
            Tri::No,
            OsCacheMode::WriteThrough,
            Tri::No,
        );
        a.device.logical_block = 512;
        a.device.physical_block = 4096;
        a.device.optimal_write = 4096;
        a.device.max_transfer = 1 << 20;
        a.device.fua_supported = Tri::Yes;
        a.device.atomic.awupf = Some(7);
        a.device.numa_node = Some(1);
        a.device.model = Some("a".to_owned());
        let mut b = member(
            Bus::Nvme,
            Tri::Yes,
            Tri::Yes,
            OsCacheMode::WriteBack,
            Tri::No,
        );
        b.device.logical_block = 4096;
        b.device.physical_block = 512;
        b.device.optimal_write = 16384;
        b.device.max_transfer = 256 << 10;
        b.device.fua_supported = Tri::No;
        b.device.multi_controller = true;
        b.device.atomic.awupf = Some(7);
        b.device.numa_node = Some(0);
        b.device.model = Some("b".to_owned());
        b.missing.insert(Missing::Smart);
        b.privilege = Privilege::Unprivileged;
        let j = weakest([a.clone(), b.clone()]).unwrap();
        let d = &j.device;
        assert_eq!((d.logical_block, d.physical_block), (4096, 4096));
        assert_eq!((d.optimal_write, d.max_transfer), (16384, 256 << 10));
        assert_eq!((d.fua_supported, d.multi_controller), (Tri::No, true));
        assert_eq!(d.atomic, AtomicFields::default());
        assert_eq!(d.numa_node, Some(1), "the first member's");
        assert_eq!(d.model, None, "neither stands for both");
        assert!(j.missing.contains(Missing::Smart));
        assert!(j.missing.contains(Missing::AtomicFields));
        assert_eq!(j.privilege, Privilege::Unprivileged);
        b.device.max_transfer = 0;
        let j = weakest([a.clone(), b]).unwrap();
        assert_eq!(j.device.max_transfer, 1 << 20, "0 is unknown");
        // Two of one model are that model; two firmwares are none.
        let mut twin = a.clone();
        twin.device.firmware = Some("1".to_owned());
        twin.device.capacity = Some(1 << 40);
        let j = weakest([a.clone(), twin.clone()]).unwrap();
        assert_eq!(j.device.capacity, None, "two sizes are none");
        assert_eq!(j.device.model.as_deref(), Some("a"));
        assert_eq!(j.device.firmware, None);
        let j = weakest([twin.clone(), twin]).unwrap();
        assert_eq!(j.device.firmware.as_deref(), Some("1"));
        assert_eq!(j.device.capacity, Some(1 << 40));
        // One disk is reported as it is.
        let alone = weakest([a.clone()]).unwrap();
        assert_eq!(alone.device, a.device);
        assert!(!alone.missing.contains(Missing::AtomicFields));
        assert!(weakest([]).is_none());
    }
}
