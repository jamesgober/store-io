//! [`StoreReport`] as JSON text (the evidence's and the decision's part, and
//! the writer: `store_io_core::json`).
//!
//! As there, every struct of this crate is taken apart field by field and
//! every name is written out: what is added has to be named here.

use store_io_core::RegionId;
use store_io_core::json::{Json, Private, learned, text};
use store_io_platform::{IoInterface, IoPath};

use crate::report::{
    EntryAt, ExtraExtent, ReadOnlyReason, ShadowCause, ShadowLoss, ShadowRollback, StalePage,
    Unavailable, UnavailableRegion,
};
use crate::v2::{DamagedSlot, Healed, MetadataReport, SlotDamage};
use crate::{NodePlacement, NumaPolicy, NumaReport, StoreReport};

impl StoreReport {
    /// The report as JSON text, for a program to store and read; its keys
    /// and names are listed in `docs/API.md` ("The report as JSON").
    ///
    /// The first key, `report`, is the form's number, 1. While it is 1, keys
    /// and names are only ever added: skip what you do not know. A value
    /// that is not known, or that this store has none of, is `null`.
    ///
    /// What names a drive, a folder or a region (a serial number, the file
    /// system's device number, a device path, a sync program, a region's
    /// name) is `null` too, and its key is listed under `withheld`: such a
    /// text is easily passed on. [`Self::to_json_with_names`] tells it.
    ///
    /// The store's own random id is always told: two reports of one store
    /// can be told to be of one. So are the drive's model and firmware, as
    /// the drive gives them, unless one holds a serial number store-io has
    /// read.
    #[must_use]
    pub fn to_json(&self) -> String {
        self.json(false)
    }

    /// [`Self::to_json`] with what names the drive, the folder and the
    /// regions. Look at it before you pass it on.
    #[must_use]
    pub fn to_json_with_names(&self) -> String {
        self.json(true)
    }

    fn json(&self, names: bool) -> String {
        let mut private = Private::new(names);
        #[allow(deprecated)] // `adjusted`, until 1.0
        let Self {
            evidence,
            decision,
            block_size,
            table_capacity,
            volume,
            owner_generation,
            read_only,
            io,
            unavailable,
            format,
            metadata,
            flushes_in_flight,
            shared_bytes,
            numa,
            // Not in the text: a key stays for good, this goes in 1.0.
            adjusted: _,
        } = self;
        let mut parts = learned(evidence, decision, &mut private);
        parts.push((
            "store",
            Json::Obj(vec![
                ("volume", Json::Str(volume.to_string())),
                ("format", Json::num(*format)),
                ("read_only", Json::Bool(*read_only)),
                // 0 of a read-only open.
                (
                    "owner_generation",
                    Json::opt(
                        (*owner_generation != 0).then_some(*owner_generation),
                        Json::Num,
                    ),
                ),
                ("block_size", Json::Num(*block_size)),
                ("table_capacity", Json::Num(*table_capacity as u64)),
                ("flushes_in_flight", Json::num(*flushes_in_flight)),
                ("shared_bytes", Json::opt(*shared_bytes, Json::Num)),
                ("io", path(io)),
                ("numa", placed(numa)),
                (
                    "unavailable",
                    Json::list(unavailable, |u| gone(u, &mut private)),
                ),
                // Of a format-1 store only the reads made again are known.
                (
                    "metadata",
                    if *format == store_io_format::slot::FORMAT_2 {
                        found(metadata, &mut private)
                    } else {
                        Json::Null
                    },
                ),
                ("retried_reads", Json::num(metadata.retried_reads)),
            ]),
        ));
        text("store", private, parts)
    }
}

fn id(r: &RegionId) -> Json {
    Json::num(r.get())
}

fn path(io: &IoPath) -> Json {
    Json::Obj(vec![
        (
            "interface",
            match io.interface {
                IoInterface::IoUring => Json::str("io-uring"),
                IoInterface::Synchronous => Json::str("synchronous"),
                IoInterface::Iocp => Json::str("iocp"),
                IoInterface::Simulator => Json::str("simulator"),
                _ => Json::str("other"),
            },
        ),
        // For people: no fixed text.
        ("reason", Json::str(&io.reason)),
        ("fallbacks", Json::Num(io.fallbacks)),
    ])
}

fn placed(numa: &NumaReport) -> Json {
    Json::Obj(vec![
        (
            "policy",
            Json::str(match numa.policy {
                NumaPolicy::Off => "off",
                NumaPolicy::DeviceNode => "device-node",
            }),
        ),
        ("node", Json::opt(numa.node, Json::num)),
        ("arena", placement(numa.arena)),
        ("flush_thread", placement(numa.flush_thread())),
    ])
}

fn placement(p: NodePlacement) -> Json {
    let (state, node, code) = match p {
        NodePlacement::NotAsked => ("not-asked", None, None),
        NodePlacement::NoNode => ("no-node", None, None),
        NodePlacement::NoThread => ("no-thread", None, None),
        NodePlacement::Unsupported => ("unsupported", None, None),
        NodePlacement::Placed { node } => ("placed", Some(node), None),
        NodePlacement::Failed { node, code } => ("failed", Some(node), Some(code)),
    };
    Json::Obj(vec![
        ("state", Json::str(state)),
        ("node", Json::opt(node, Json::num)),
        ("code", Json::opt(code, Json::Code)),
    ])
}

fn gone(u: &UnavailableRegion, private: &mut Private) -> Json {
    let UnavailableRegion {
        name,
        id: region,
        kind,
        reason,
    } = u;
    let (why, needed, actual) = match reason {
        Unavailable::ContainerShort { needed, actual } => {
            ("container-short", Some(*needed), Some(*actual))
        }
        Unavailable::HeaderUnreadable => ("header-unreadable", None, None),
        Unavailable::HeaderInvalid => ("header-invalid", None, None),
        Unavailable::HeaderMismatch => ("header-mismatch", None, None),
        Unavailable::HeaderReleased => ("header-released", None, None),
        Unavailable::EntryInvalid => ("entry-invalid", None, None),
        Unavailable::ExtentsInvalid => ("extents-invalid", None, None),
        Unavailable::Overlaps => ("overlaps", None, None),
        Unavailable::NameTaken => ("name-taken", None, None),
    };
    Json::Obj(vec![
        ("id", id(region)),
        (
            "name",
            private.of("store.unavailable.name", Json::str(name)),
        ),
        ("kind", Json::str(kind.word())),
        ("reason", Json::str(why)),
        ("needed", Json::opt(needed, Json::Num)),
        ("actual", Json::opt(actual, Json::Num)),
    ])
}

fn found(m: &MetadataReport, private: &mut Private) -> Json {
    let MetadataReport {
        clean_close,
        stale_pages,
        lost_pages,
        volume_stale,
        healed,
        frozen,
        read_only_reason,
        // Beside this object: a format-1 store has them too.
        retried_reads: _,
        damaged_slots,
        invalid_entries,
        extra_extents,
        superseded,
        shares_reserved,
        stale_page_agreement,
        lost_header_writes,
        shadow_rollbacks,
        truncated,
    } = m;
    let healed = healed.map(|h| match h {
        Healed::VolumeRecord => Json::Obj(vec![("page", Json::Null)]),
        Healed::Page(p) => Json::Obj(vec![("page", Json::num(p))]),
    });
    let read_only = read_only_reason.as_ref().map(|r| match r {
        ReadOnlyReason::DamagedMetadata => "damaged-metadata",
        ReadOnlyReason::NewerFeature => "newer-feature",
        ReadOnlyReason::SmallBlocks => "small-blocks",
    });
    Json::Obj(vec![
        ("clean_close", Json::Bool(*clean_close)),
        ("frozen", Json::Bool(*frozen)),
        ("volume_stale", Json::Bool(*volume_stale)),
        ("stale_pages", Json::list(stale_pages, |p| Json::num(*p))),
        ("lost_pages", Json::list(lost_pages, |p| Json::num(*p))),
        // An object, its page `null` for the volume record.
        ("healed", Json::opt(healed, |h| h)),
        ("read_only_reason", Json::opt(read_only, Json::str)),
        ("damaged_slots", Json::list(damaged_slots, damaged)),
        (
            "invalid_entries",
            Json::list(invalid_entries, |EntryAt { page, seq }| {
                Json::Obj(vec![("page", Json::num(*page)), ("seq", Json::num(*seq))])
            }),
        ),
        (
            "extra_extents",
            Json::list(
                extra_extents,
                |ExtraExtent {
                     region,
                     offset,
                     len,
                 }| {
                    Json::Obj(vec![
                        ("region", id(region)),
                        ("offset", Json::Num(*offset)),
                        ("len", Json::Num(*len)),
                    ])
                },
            ),
        ),
        ("superseded", Json::list(superseded, id)),
        ("shares_reserved", Json::list(shares_reserved, id)),
        (
            "stale_page_agreement",
            Json::list(
                stale_page_agreement,
                |StalePage {
                     page,
                     headers_agree,
                 }| {
                    Json::Obj(vec![
                        ("page", Json::num(*page)),
                        ("headers_agree", Json::Bool(*headers_agree)),
                    ])
                },
            ),
        ),
        ("lost_header_writes", Json::list(lost_header_writes, id)),
        (
            "shadow_rollbacks",
            Json::list(shadow_rollbacks, |r| rollback(r, private)),
        ),
        ("truncated", Json::Bool(*truncated)),
    ])
}

fn damaged(s: &DamagedSlot) -> Json {
    let DamagedSlot {
        page,
        slot_b,
        damage,
    } = s;
    Json::Obj(vec![
        // `null`: the volume record.
        ("page", Json::opt(*page, Json::num)),
        ("slot", Json::str(if *slot_b { "b" } else { "a" })),
        (
            "damage",
            Json::str(match damage {
                SlotDamage::Older => "older",
                SlotDamage::InFlight => "in-flight",
                SlotDamage::Damage => "damage",
            }),
        ),
    ])
}

fn rollback(r: &ShadowRollback, private: &mut Private) -> Json {
    let ShadowRollback {
        name,
        id: region,
        version,
        loss,
        cause,
    } = r;
    let (lost, of) = match loss {
        ShadowLoss::Lost { version } => ("lost", Some(*version)),
        ShadowLoss::PossiblyLost { version } => ("possibly-lost", Some(*version)),
        ShadowLoss::NoneLost => ("none-lost", None),
    };
    Json::Obj(vec![
        ("id", id(region)),
        (
            "name",
            private.of("store.metadata.shadow_rollbacks.name", Json::str(name)),
        ),
        ("version", Json::Num(*version)),
        ("loss", Json::str(lost)),
        ("lost_version", Json::opt(of, Json::Num)),
        (
            "cause",
            Json::str(match cause {
                ShadowCause::UncleanStop => "unclean-stop",
                ShadowCause::Decayed => "decayed",
            }),
        ),
    ])
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use store_io_core::evidence::{Evidence, PlatformKind};

    /// The value on one line, without its spaces.
    fn line(v: &Json) -> String {
        v.written().split_whitespace().collect()
    }

    fn told() -> Private {
        Private::new(true)
    }

    fn region(n: u64) -> RegionId {
        RegionId::from_raw(n)
    }

    /// Changing one of these breaks the programs that read a report. Add
    /// to them, and to `docs/API.md`; change nothing.
    #[test]
    fn test_what_the_open_found() {
        let m = MetadataReport {
            clean_close: true,
            stale_pages: vec![1],
            lost_pages: vec![2, 3],
            volume_stale: true,
            healed: Some(Healed::Page(4)),
            frozen: true,
            read_only_reason: Some(ReadOnlyReason::DamagedMetadata),
            retried_reads: 5,
            damaged_slots: vec![
                DamagedSlot {
                    page: None,
                    slot_b: false,
                    damage: SlotDamage::Older,
                },
                DamagedSlot {
                    page: Some(6),
                    slot_b: true,
                    damage: SlotDamage::InFlight,
                },
                DamagedSlot {
                    page: Some(7),
                    slot_b: true,
                    damage: SlotDamage::Damage,
                },
            ],
            invalid_entries: vec![EntryAt::new(8, 9)],
            extra_extents: vec![ExtraExtent {
                region: region(10),
                offset: 11,
                len: 12,
            }],
            superseded: vec![region(13)],
            shares_reserved: vec![region(14)],
            stale_page_agreement: vec![StalePage {
                page: 15,
                headers_agree: true,
            }],
            lost_header_writes: vec![region(16)],
            shadow_rollbacks: Vec::new(),
            truncated: true,
        };
        let want = concat!(
            r#"{"clean_close":true,"frozen":true,"volume_stale":true,"stale_pages":[1],"#,
            r#""lost_pages":[2,3],"healed":{"page":4},"read_only_reason":"damaged-metadata","#,
            r#""damaged_slots":[{"page":null,"slot":"a","damage":"older"},"#,
            r#"{"page":6,"slot":"b","damage":"in-flight"},"#,
            r#"{"page":7,"slot":"b","damage":"damage"}],"invalid_entries":[{"page":8,"seq":9}],"#,
            r#""extra_extents":[{"region":10,"offset":11,"len":12}],"superseded":[13],"#,
            r#""shares_reserved":[14],"stale_page_agreement":[{"page":15,"headers_agree":true}],"#,
            r#""lost_header_writes":[16],"shadow_rollbacks":[],"truncated":true}"#,
        );
        assert_eq!(line(&found(&m, &mut told())), want);
        let none = line(&found(&MetadataReport::default(), &mut told()));
        assert!(none.contains(r#""healed":null,"read_only_reason":null"#));
        for (r, word) in [
            (ReadOnlyReason::NewerFeature, "newer-feature"),
            (ReadOnlyReason::SmallBlocks, "small-blocks"),
        ] {
            let m = MetadataReport {
                healed: Some(Healed::VolumeRecord),
                read_only_reason: Some(r),
                ..MetadataReport::default()
            };
            let t = line(&found(&m, &mut told()));
            let want = format!(r#""healed":{{"page":null}},"read_only_reason":"{word}""#);
            assert!(t.contains(&want), "{t}");
        }
    }

    #[test]
    fn test_rollbacks() {
        let mut r = ShadowRollback {
            name: "tree".to_owned(),
            id: region(3),
            version: 7,
            loss: ShadowLoss::Lost { version: 8 },
            cause: ShadowCause::UncleanStop,
        };
        assert_eq!(
            line(&rollback(&r, &mut told())),
            r#"{"id":3,"name":"tree","version":7,"loss":"lost","lost_version":8,"cause":"unclean-stop"}"#
        );
        r.loss = ShadowLoss::PossiblyLost { version: 9 };
        r.cause = ShadowCause::Decayed;
        assert_eq!(
            line(&rollback(&r, &mut Private::new(false))),
            r#"{"id":3,"name":null,"version":7,"loss":"possibly-lost","lost_version":9,"cause":"decayed"}"#
        );
        r.loss = ShadowLoss::NoneLost;
        let t = line(&rollback(&r, &mut told()));
        assert!(
            t.contains(r#""loss":"none-lost","lost_version":null"#),
            "{t}"
        );
    }

    #[test]
    fn test_regions_not_to_be_had() {
        use store_io_format::meta::RegionKind;
        let of = |kind, reason, private: &mut Private| {
            line(&gone(
                &UnavailableRegion {
                    name: "wal".to_owned(),
                    id: region(2),
                    kind,
                    reason,
                },
                private,
            ))
        };
        let short = Unavailable::ContainerShort {
            needed: 9,
            actual: 5,
        };
        assert_eq!(
            of(RegionKind::Append, short, &mut told()),
            r#"{"id":2,"name":"wal","kind":"append","reason":"container-short","needed":9,"actual":5}"#
        );
        for (reason, word) in [
            (Unavailable::HeaderUnreadable, "header-unreadable"),
            (Unavailable::HeaderInvalid, "header-invalid"),
            (Unavailable::HeaderMismatch, "header-mismatch"),
            (Unavailable::HeaderReleased, "header-released"),
            (Unavailable::EntryInvalid, "entry-invalid"),
            (Unavailable::ExtentsInvalid, "extents-invalid"),
            (Unavailable::Overlaps, "overlaps"),
            (Unavailable::NameTaken, "name-taken"),
        ] {
            let mut private = Private::new(false);
            assert_eq!(
                of(RegionKind::Page, reason, &mut private),
                format!(
                    r#"{{"id":2,"name":null,"kind":"page","reason":"{word}","needed":null,"actual":null}}"#
                )
            );
        }
        assert_eq!(
            [RegionKind::Slot, RegionKind::Shadow].map(RegionKind::word),
            ["slot", "shadow"]
        );
    }

    /// The pool's place and the flush thread's are not taken for each other.
    #[test]
    fn test_each_place_has_its_own_key() {
        let mut ev = Evidence::unknown(PlatformKind::Linux);
        ev.device.numa_node = Some(3);
        let pool = store_io_buf::NodeBinding::Placed(3);
        let numa = NumaReport::new(NumaPolicy::DeviceNode, &ev, pool);
        assert_eq!(
            line(&placed(&numa)),
            concat!(
                r#"{"policy":"device-node","node":3,"#,
                r#""arena":{"state":"placed","node":3,"code":null},"#,
                r#""flush_thread":{"state":"no-thread","node":null,"code":null}}"#
            )
        );
    }

    #[test]
    fn test_paths_and_places() {
        for (interface, word) in [
            (IoInterface::IoUring, "io-uring"),
            (IoInterface::Synchronous, "synchronous"),
            (IoInterface::Iocp, "iocp"),
            (IoInterface::Simulator, "simulator"),
            (IoInterface::Other, "other"),
        ] {
            assert_eq!(
                line(&path(&IoPath::new(interface, "why").with_fallbacks(3))),
                format!(r#"{{"interface":"{word}","reason":"why","fallbacks":3}}"#)
            );
        }
        for (p, want) in [
            (NodePlacement::NotAsked, r#""not-asked","node":null"#),
            (NodePlacement::NoNode, r#""no-node","node":null"#),
            (NodePlacement::NoThread, r#""no-thread","node":null"#),
            (NodePlacement::Unsupported, r#""unsupported","node":null"#),
            (NodePlacement::Placed { node: 1 }, r#""placed","node":1"#),
        ] {
            assert_eq!(
                line(&placement(p)),
                format!(r#"{{"state":{want},"code":null}}"#)
            );
        }
        let failed = NodePlacement::Failed { node: 2, code: -22 };
        assert_eq!(
            line(&placement(failed)),
            r#"{"state":"failed","node":2,"code":-22}"#
        );
    }
}
