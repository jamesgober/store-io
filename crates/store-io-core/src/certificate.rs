//! Power-cut certificates: which drives were tested, and whether the probed
//! one is among them.
//!
//! A certificate is store-io's own statement about one drive (model,
//! firmware, capacity and block format): in a counted number of cuts of the
//! drive's own power, store-io lost nothing it had acknowledged. The list is
//! compiled in ([`CERTIFICATES`]) and matched against the evidence the probe
//! read, so nothing a caller passes to a store can claim one. For a caller's own word there is
//! [`Trust::attestation`](crate::decide::Trust::attestation), whose receipts
//! say so.
//!
//! The list is empty until the first drive has passed.

use crate::class::{CertId, DurabilityClass, Missing};
use crate::evidence::{Bus, Evidence, FsKind, PlatformKind, StackLayer};

/// One drive that passed the power-cut test, and what it passed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Certificate {
    /// The number receipts carry and the published log is filed under.
    pub id: CertId,
    /// Model, as the drive reports it, surrounding spaces trimmed.
    pub model: &'static str,
    /// Firmware revision, as the drive reports it.
    pub firmware: &'static str,
    /// Capacity in bytes, of the namespace tested.
    pub capacity: u64,
    /// Logical block size in bytes.
    pub logical_block: u32,
    /// The systems and file systems it was tested on.
    pub on: &'static [(PlatformKind, FsKind)],
    /// What was tested. [`DurabilityClass::PowerSafe`]: completed writes
    /// survived with no flush sent. [`DurabilityClass::FlushRequired`]:
    /// flushed writes survived, so the drive's flushes are honest; it
    /// promotes nothing.
    pub class: DurabilityClass,
}

/// Every certificate this version of store-io knows. None yet.
pub const CERTIFICATES: &[Certificate] = &[];

/// What a list says of the probed drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Match {
    /// Nothing: its model is on no certificate, or was not read.
    Unlisted,
    /// Its model is listed, but no certificate covers what was probed.
    Differs,
    /// This certificate covers it.
    Holds(Certificate),
}

/// Looks the probed drive up in `list`.
pub(crate) fn find(ev: &Evidence, list: &[Certificate]) -> Match {
    let mut found = Match::Unlisted;
    for c in list {
        if ev.device.model.as_deref() != Some(c.model) {
            continue;
        }
        if covers(ev, c) {
            return Match::Holds(*c);
        }
        found = Match::Differs;
    }
    found
}

/// Whether `c`, a certificate for this model, covers the rest of what was
/// probed. A fact that was not read never matches.
fn covers(ev: &Evidence, c: &Certificate) -> bool {
    let d = &ev.device;
    // The test cuts one drive's power, with nothing between it and the file
    // system but mappings that only shift addresses (partitions, an ordinary
    // LVM volume). Windows does not list its layers, so nothing matches
    // there until the probe can: encryption or a caching filter would look
    // like a bare partition.
    let one_drive = d.identity.complete && d.identity.devices.len() == 1;
    let plain =
        !ev.missing.contains(Missing::Stack) && ev.stack.iter().all(|l| *l == StackLayer::Linear);
    d.bus == Bus::Nvme
        && d.firmware.as_deref() == Some(c.firmware)
        && d.capacity == Some(c.capacity)
        && d.logical_block == c.logical_block
        && c.on.contains(&(ev.platform, ev.fs.kind))
        && one_drive
        && plain
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::evidence::Tri;
    use crate::identity::{DeviceId, DeviceIdentity, DeviceNode};

    /// A drive that passed as `class`.
    pub(crate) const fn listed(id: u64, class: DurabilityClass) -> Certificate {
        Certificate {
            id: CertId(id),
            model: "ACME DC1",
            firmware: "1.0",
            capacity: 960_197_124_096,
            logical_block: 4096,
            on: &[
                (PlatformKind::Linux, FsKind::Ext4),
                (PlatformKind::Windows, FsKind::Ntfs),
                (PlatformKind::MacOs, FsKind::Apfs),
            ],
            class,
        }
    }

    /// Makes `ev` that drive, on its own.
    pub(crate) fn become_listed(ev: &mut Evidence) {
        let c = listed(1, DurabilityClass::PowerSafe);
        let d = &mut ev.device;
        d.bus = Bus::Nvme;
        d.model = Some(c.model.to_owned());
        d.firmware = Some(c.firmware.to_owned());
        d.capacity = Some(c.capacity);
        d.logical_block = c.logical_block;
        d.identity = DeviceIdentity::new(vec![drive(0)], true);
    }

    fn drive(minor: u32) -> DeviceId {
        DeviceId::node(DeviceNode::Linux { major: 259, minor })
    }

    fn probed() -> Evidence {
        let mut ev = Evidence::unknown(PlatformKind::Linux);
        ev.fs.kind = FsKind::Ext4;
        ev.fs.direct_io = Tri::Yes;
        become_listed(&mut ev);
        ev
    }

    type Edit = fn(&mut Evidence);

    /// What is wrong with a list, if anything: an entry an unread fact would
    /// match, a repeated number, or two entries that cover one drive.
    fn fault(list: &[Certificate]) -> Option<&'static str> {
        for (i, c) in list.iter().enumerate() {
            let named = |s: &str| !s.is_empty() && s.trim() == s;
            if !named(c.model) || !named(c.firmware) {
                return Some("name");
            }
            if c.capacity == 0 || c.logical_block == 0 || c.on.is_empty() {
                return Some("empty");
            }
            if !c.class.allows_durable() {
                return Some("class");
            }
            for o in &list[..i] {
                if o.id == c.id {
                    return Some("number");
                }
                if (o.model, o.firmware, o.capacity, o.logical_block)
                    == (c.model, c.firmware, c.capacity, c.logical_block)
                    && o.on.iter().any(|x| c.on.contains(x))
                {
                    return Some("overlap");
                }
            }
        }
        None
    }

    type Flaw = fn(&mut Certificate);

    #[test]
    fn test_the_list_is_sound() {
        assert_eq!(fault(CERTIFICATES), None);
        let good = listed(1, DurabilityClass::PowerSafe);
        let mut other = listed(2, DurabilityClass::FlushRequired);
        assert_eq!(fault(&[good, other]), Some("overlap"));
        other.firmware = "1.1";
        assert_eq!(fault(&[good, other]), None);
        other.id = good.id;
        assert_eq!(fault(&[good, other]), Some("number"));
        let edits: [(&str, Flaw); 6] = [
            ("name", |c| c.model = "ACME DC1 "),
            ("name", |c| c.firmware = ""),
            ("empty", |c| c.capacity = 0),
            ("empty", |c| c.logical_block = 0),
            ("empty", |c| c.on = &[]),
            ("class", |c| c.class = DurabilityClass::Unverified),
        ];
        for (what, edit) in edits {
            let mut c = good;
            edit(&mut c);
            assert_eq!(fault(&[c]), Some(what));
        }
    }

    #[test]
    fn test_no_drive_is_certified_yet() {
        assert_eq!(CERTIFICATES, &[]);
        assert_eq!(find(&probed(), CERTIFICATES), Match::Unlisted);
    }

    #[test]
    fn test_a_certificate_covers_the_exact_drive_only() {
        let power = listed(1, DurabilityClass::PowerSafe);
        let list = [power];
        assert_eq!(find(&probed(), &list), Match::Holds(power));
        let mut partition = probed();
        partition.stack.push(StackLayer::Linear);
        assert_eq!(find(&partition, &list), Match::Holds(power));

        let edits: [(&str, Edit); 15] = [
            ("newer firmware", |e| {
                e.device.firmware = Some("1.1".to_owned());
            }),
            ("firmware unread", |e| e.device.firmware = None),
            ("capacity", |e| e.device.capacity = Some(1)),
            ("capacity unread", |e| e.device.capacity = None),
            ("block format", |e| e.device.logical_block = 512),
            ("format unread", |e| e.device.logical_block = 0),
            ("bus", |e| e.device.bus = Bus::Usb),
            ("file system", |e| e.fs.kind = FsKind::Xfs),
            ("system", |e| e.platform = PlatformKind::Windows),
            ("encryption", |e| e.stack.push(StackLayer::Crypt)),
            ("array", |e| e.stack.push(StackLayer::Mirror)),
            ("layers unseen", |e| e.missing.insert(Missing::Stack)),
            ("two drives", |e| e.device.identity.devices.push(drive(1))),
            ("no drive", |e| e.device.identity.devices.clear()),
            ("a hidden member", |e| e.device.identity.complete = false),
        ];
        for (what, edit) in edits {
            let mut ev = probed();
            edit(&mut ev);
            assert_eq!(find(&ev, &list), Match::Differs, "{what}");
        }
        for model in [None, Some("ACME DC2".to_owned())] {
            let mut ev = probed();
            ev.device.model = model;
            assert_eq!(find(&ev, &list), Match::Unlisted);
        }
    }

    /// Two firmwares of one model, each with its own certificate: the one
    /// that covers the drive counts, wherever it stands in the list.
    #[test]
    fn test_the_covering_certificate_is_found_among_a_models_others() {
        let old = listed(1, DurabilityClass::PowerSafe);
        let mut new = listed(2, DurabilityClass::PowerSafe);
        new.firmware = "1.1";
        for list in [[old, new], [new, old]] {
            assert_eq!(find(&probed(), &list), Match::Holds(old));
        }
    }
}
