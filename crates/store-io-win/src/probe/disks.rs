//! One set of device facts for a volume on several disks.

use store_io_core::class::{DurabilityClass, Missing};
use store_io_core::decide::{Trust, decide};
use store_io_core::evidence::{DeviceFacts, Evidence, FsKind, PlatformKind, Tri};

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

/// A bus the class decision refuses outranks one it does not.
fn bus_rank(b: store_io_core::evidence::Bus) -> u8 {
    use store_io_core::evidence::Bus;
    match b {
        Bus::Ram => 0,
        Bus::Usb | Bus::Virtual | Bus::Remote => 1,
        Bus::Nvme | Bus::Sata | Bus::Scsi | Bus::Unknown => 3,
        _ => 2,
    }
}

/// How far a disk with these facts is trusted, lowest first, on a file
/// system that hides nothing. Of two alike, one whose cache is known comes
/// first: another's failed backup is then not taken for one of a drive that
/// may have no cache.
fn standing(d: &DeviceFacts) -> (u8, bool) {
    let mut ev = Evidence::unknown(PlatformKind::Windows);
    ev.fs.kind = FsKind::Ntfs;
    ev.fs.direct_io = Tri::Yes;
    ev.fs.cow = Tri::No;
    ev.device = d.clone();
    let class = match decide(&ev, &Trust::default()).class {
        DurabilityClass::PowerSafe => 3,
        DurabilityClass::FlushRequired => 2,
        DurabilityClass::Unverified => 1,
        _ => 0,
    };
    (class, d.cache_present != Tri::Yes)
}

/// `ev`, read of one disk of a volume, weakened by what `other` says of
/// another: a volume holds what it acknowledged on every disk, so it is as
/// durable as the weakest of them. `None`: a disk that could not be read.
pub(super) fn weaken(ev: &mut Evidence, other: Option<Evidence>) {
    let o = other.unwrap_or_else(|| {
        let mut o = Evidence::unknown(ev.platform);
        super::nothing_read(&mut o);
        o
    });
    // The facts of the disk are all that is read of `o`; its file system's
    // and platform's are not filled.
    for l in o.stack {
        if !ev.stack.contains(&l) {
            ev.stack.push(l);
        }
    }
    ev.missing = ev.missing.union(o.missing);
    if o.privilege != ev.privilege {
        ev.privilege = store_io_core::evidence::Privilege::Unprivileged;
    }
    ev.hypervisor = ev.hypervisor.or(o.hypervisor);
    let (d, mut o) = (&mut ev.device, o.device);
    // The cache facts go together: those of the disk trusted least stand.
    if standing(&o) < standing(d) {
        std::mem::swap(&mut d.cache_present, &mut o.cache_present);
        std::mem::swap(&mut d.cache_enabled, &mut o.cache_enabled);
        std::mem::swap(&mut d.os_cache_mode, &mut o.os_cache_mode);
    }
    d.backup_failed = any(d.backup_failed, o.backup_failed);
    d.os_flush_supported = all(d.os_flush_supported, o.os_flush_supported);
    d.user_power_protection = any(d.user_power_protection, o.user_power_protection);
    d.fua_supported = all(d.fua_supported, o.fua_supported);
    if bus_rank(o.bus) < bus_rank(d.bus) {
        d.bus = o.bus;
    }
    if d.model != o.model {
        // Two models are not one: a certificate is for one of them.
        d.model = None;
        d.firmware = None;
    }
    if d.firmware != o.firmware {
        d.firmware = None;
    }
    // The volume's length is neither disk's.
    d.capacity = None;
    d.logical_block = d.logical_block.max(o.logical_block);
    d.physical_block = d.physical_block.max(o.physical_block);
    d.optimal_write = d.optimal_write.max(o.optimal_write);
    // 0 is unknown.
    d.max_transfer = match (d.max_transfer, o.max_transfer) {
        (0, n) | (n, 0) => n,
        (x, y) => x.min(y),
    };
    // One write may be split between disks: no unit is promised whole.
    d.atomic = Default::default();
    d.multi_controller |= o.multi_controller;
    ev.missing.insert(Missing::AtomicFields);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::field_reassign_with_default)]
mod tests {
    use store_io_core::evidence::{Bus, OsCacheMode};

    use super::*;

    const TRI: [Tri; 3] = [Tri::Yes, Tri::No, Tri::Unknown];

    /// Every disk the class decision tells apart by its caches and flushes.
    fn disks() -> Vec<Evidence> {
        let mut out = Vec::new();
        for present in TRI {
            for enabled in TRI {
                for failed in TRI {
                    for flush in TRI {
                        for dropped in [Tri::No, Tri::Yes] {
                            let mut ev = Evidence::unknown(PlatformKind::Windows);
                            ev.fs.kind = FsKind::Ntfs;
                            ev.fs.direct_io = Tri::Yes;
                            ev.fs.cow = Tri::No;
                            let d = &mut ev.device;
                            d.bus = Bus::Nvme;
                            d.cache_present = present;
                            d.cache_enabled = enabled;
                            d.backup_failed = failed;
                            d.os_flush_supported = flush;
                            d.user_power_protection = dropped;
                            for mode in [
                                OsCacheMode::WriteBack,
                                OsCacheMode::WriteThrough,
                                OsCacheMode::Unknown,
                            ] {
                                let mut ev = ev.clone();
                                ev.device.os_cache_mode = mode;
                                out.push(ev);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// How far a class is trusted.
    fn rank(ev: &Evidence) -> u8 {
        match decide(ev, &Trust::default()).class {
            DurabilityClass::PowerSafe => 3,
            DurabilityClass::FlushRequired => 2,
            DurabilityClass::Unverified => 1,
            _ => 0,
        }
    }

    /// Over every pair: the volume is trusted no further than either disk,
    /// and no less than needed where both are alike.
    #[test]
    fn test_a_volume_is_as_safe_as_its_weakest_disk() {
        let disks = disks();
        let ranks: Vec<u8> = disks.iter().map(rank).collect();
        assert!((0..=3).all(|r| ranks.contains(&r)), "every class is there");
        for (a, &ra) in disks.iter().zip(&ranks) {
            for (b, &rb) in disks.iter().zip(&ranks) {
                let mut v = a.clone();
                weaken(&mut v, Some(b.clone()));
                assert!(
                    rank(&v) <= ra.min(rb),
                    "{:?}\n{:?}\n{:?}",
                    a.device,
                    b.device,
                    v.device
                );
                if a == b {
                    assert_eq!(rank(&v), ra, "{:?}", a.device);
                }
            }
            // A disk nobody could ask.
            let mut v = a.clone();
            weaken(&mut v, None);
            assert!(rank(&v) <= ra.min(1), "{:?}", v.device);
        }
    }

    #[test]
    fn test_two_disks_share_no_name_and_promise_no_whole_write() {
        let disk = |model: &str, bus: Bus, block: u32, transfer: u32| {
            let mut ev = Evidence::unknown(PlatformKind::Windows);
            let d = &mut ev.device;
            d.model = Some(model.to_owned());
            d.firmware = Some("1".to_owned());
            d.bus = bus;
            d.logical_block = block;
            d.max_transfer = transfer;
            d.capacity = Some(1 << 40);
            d.atomic.awupf = Some(7);
            ev
        };
        let mut v = disk("a", Bus::Nvme, 512, 1 << 20);
        weaken(&mut v, Some(disk("b", Bus::Usb, 4096, 1 << 17)));
        let d = &v.device;
        assert_eq!((&d.model, &d.firmware, d.capacity), (&None, &None, None));
        assert_eq!(
            (d.bus, d.logical_block, d.max_transfer),
            (Bus::Usb, 4096, 1 << 17)
        );
        assert_eq!(d.atomic, Default::default());
        assert!(v.missing.contains(Missing::AtomicFields));
        let mut v = disk("a", Bus::Nvme, 512, 0);
        weaken(&mut v, Some(disk("a", Bus::Nvme, 512, 1 << 17)));
        assert_eq!(v.device.model.as_deref(), Some("a"));
        assert_eq!(v.device.firmware.as_deref(), Some("1"));
        assert_eq!(v.device.max_transfer, 1 << 17);
    }
}
