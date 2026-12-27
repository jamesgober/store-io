//! `copy_store` sharing blocks (D-198, V7e): a copy whose regions' data share the
//! source's blocks (range clones) instead of being written, the same store
//! as `copy_store` builds; only from a format-2 source closed cleanly, into
//! a target on the same file system whose clone block divides the store's
//! block. Anything else is written (`Prefer`) or refused (`Require`), also
//! when the first clone finds no block sharing; a later clone that fails
//! fails the copy, which leaves no store under the target name. Both
//! stores' next writable opens find the sharing.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use
)]

use std::path::{Path, PathBuf};

use store_io_core::class::{DurabilityClass, Reason};
use store_io_core::error::{Capability, Error, NotWrittenCause, Op, ReserveTag};
use store_io_core::evidence::SharedExtents;
use store_io_engine::{
    CONTAINER, COPYING, CopyOptions, CopyReport, RegionOptions, ShareBlocks, Store, StoreOptions,
    copy_store,
};
use store_io_format::meta::RegionKind;
use store_io_platform::{FileMode, FileName, Platform, ReleaseHow};
use store_io_sim::world::TraceEvent;
use store_io_sim::{CrashMode, DeviceKind, SimConfig, SimPlatform};

const B: u64 = 4096;
const FROM: &str = "/from";
const TO: &str = "/to";
/// The slot's object (written, never shared).
const OBJECT: &[u8] = b"the manifest";

fn opts(format: u16) -> StoreOptions {
    StoreOptions::default()
        .with_container_format(format)
        .with_keyed_fill(true)
}

/// A power-safe world (with `cfg`'s devices) whose file system shares
/// blocks, a closed format-2 source in `FROM`.
fn world_with(cfg: SimConfig) -> SimPlatform {
    let p = SimPlatform::new(cfg);
    p.with_world(|w| w.set_shared_blocks(true));
    drop(source(&p, 2));
    p
}

fn world(seed: u64) -> SimPlatform {
    world_with(SimConfig::power_safe(seed))
}

/// A source store in `FROM` of `format`: an append region of records, a
/// page region with a page written, a slot with an object, an empty page
/// region; in format 2 also a capped region grown within its cap and a
/// region grown into a second extent.
fn source(p: &SimPlatform, format: u16) -> Store<SimPlatform> {
    let s = Store::create(p.clone(), Path::new(FROM), opts(format)).unwrap();
    let a = s.provision_append_region("log", 64 * B).unwrap();
    for i in 0..10u8 {
        a.append_durable(&[i + 1; B as usize]).unwrap();
    }
    let pages = s.provision_page_region("pages", 32 * B).unwrap();
    pages
        .write_durable(pages.pos(5 * B).unwrap(), &[0xAB; B as usize])
        .unwrap();
    s.provision_slot("manifest")
        .unwrap()
        .commit(OBJECT)
        .unwrap();
    s.provision_page_region("empty", 0).unwrap();
    if format == 2 {
        let capped = s
            .provision_page_region_with(
                "capped",
                RegionOptions::default()
                    .with_size(8 * B)
                    .with_max_size(64 * B),
            )
            .unwrap();
        capped.grow(16 * B).unwrap();
        let grown = s.provision_page_region("grown", 8 * B).unwrap();
        s.provision_page_region("between", 8 * B).unwrap();
        grown.grow(12 * B).unwrap();
        grown
            .write_durable(grown.pos(10 * B).unwrap(), &[9; B as usize])
            .unwrap();
    }
    s
}

fn copy(p: &SimPlatform, share: ShareBlocks) -> Result<CopyReport, Error> {
    let c = CopyOptions::default().with_store(opts(2)).with_share(share);
    copy_store(p.clone(), Path::new(FROM), Path::new(TO), c)
}

/// Whether `TO` holds a store, or a copy's leftover under its temporary
/// name (durable entries).
fn in_target(p: &SimPlatform) -> (bool, bool) {
    let has = |n| p.with_world(|w| w.media_of(&PathBuf::from(TO), n).is_some());
    (has(CONTAINER), has(COPYING))
}

/// A region's whole data.
fn data(s: &Store<SimPlatform>, name: &str, kind: RegionKind) -> Vec<u8> {
    match kind {
        RegionKind::Append => {
            let a = s.append_region(name).unwrap();
            let mut x = vec![0u8; a.size() as usize];
            a.read(0, &mut x).unwrap();
            x
        }
        RegionKind::Page => {
            let a = s.page_region(name).unwrap();
            let mut x = vec![0u8; a.size() as usize];
            if !x.is_empty() {
                a.read(a.pos(0).unwrap(), &mut x).unwrap();
            }
            x
        }
        RegionKind::Slot => s.slot(name).unwrap().read().unwrap().unwrap_or_default(),
        other => panic!("{name}: {other:?}"),
    }
}

/// The target in `TO` holds every source region with its kind, size,
/// generation and data. Returns it, opened read-only.
fn same(p: &SimPlatform) -> Store<SimPlatform> {
    let src = Store::open_readonly(p.clone(), Path::new(FROM), opts(2)).unwrap();
    let dst = Store::open_readonly(p.clone(), Path::new(TO), opts(2)).unwrap();
    let mut want = src.regions();
    let mut got = dst.regions();
    want.sort_by(|a, b| a.name.cmp(&b.name));
    got.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(got, want, "the same regions");
    for (name, kind) in want.iter().map(|r| (&r.name, &r.kind)) {
        assert!(data(&src, name, *kind) == data(&dst, name, *kind), "{name}");
    }
    dst
}

/// The data bytes `report` copied that a share could cover (all but the
/// slot's object).
fn shareable(report: &CopyReport) -> u64 {
    report.bytes - OBJECT.len() as u64
}

/// The bytes written since the trace's event `from`.
fn written_since(p: &SimPlatform, from: usize) -> u64 {
    p.with_world(|w| {
        w.trace()[from..]
            .iter()
            .map(|e| match e {
                TraceEvent::Write { len, .. } => *len,
                _ => 0,
            })
            .sum()
    })
}

/// Every region's data shared, in one clone per source run (the grown
/// region's two runs two clones): the same store as a written copy, the
/// shared bytes reported, nothing of the data written, all of it durable
/// when the copy returns (a power cut then keeps it). Both stores' next
/// writable opens find the sharing (power-safe devices run at
/// flush-required); an overwrite in the copy leaves the source's bytes.
#[test]
fn test_a_shared_copy_shares_every_region_s_data() {
    let p = world(1);
    let from = p.with_world(|w| w.trace().len());
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!((r.regions, r.source_format), (7, 2));
    assert_eq!(r.shared_bytes, shareable(&r));
    // log, pages, empty (a region provisioned empty holds a block),
    // capped, grown (two runs), between.
    assert_eq!(r.shared_bytes, (64 + 32 + 1 + 16 + 12 + 8) * B);
    assert_eq!(p.with_world(|w| w.clones()), 7);
    let written = written_since(&p, from);
    // Durable once the copy returns: a power cut keeps it whole.
    p.with_world(|w| w.crash(&CrashMode::Random));
    drop(same(&p));
    assert_eq!(in_target(&p), (true, false));

    // A written copy of the same source writes the data too.
    let q = world(1);
    let from = q.with_world(|w| w.trace().len());
    let n = copy(&q, ShareBlocks::Never).unwrap();
    assert_eq!((n.shared_bytes, n.bytes), (0, r.bytes));
    assert_eq!(q.with_world(|w| w.clones()), 0);
    let full = written_since(&q, from);
    assert_eq!(
        full - written,
        r.shared_bytes,
        "the shared bytes never written"
    );

    // Both share blocks now: each writable open finds it.
    let dst = Store::open(p.clone(), Path::new(TO), opts(2)).unwrap();
    assert_eq!(dst.report().shared(), SharedExtents::Yes);
    assert_eq!(dst.report().decision.class, DurabilityClass::FlushRequired);
    let c = dst.page_region("capped").unwrap();
    assert_eq!((c.size(), c.capacity()), (16 * B, 64 * B), "the cap kept");
    let e = c.grow(65 * B).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NoSpace {
                tag: ReserveTag::RegionLimit,
                ..
            }
        ),
        "{e:?}"
    );
    let pages = dst.page_region("pages").unwrap();
    pages
        .write_durable(pages.pos(5 * B).unwrap(), &[0xCD; B as usize])
        .unwrap();
    drop((c, pages, dst));
    let src = Store::open(p.clone(), Path::new(FROM), opts(2)).unwrap();
    assert_eq!(src.report().shared(), SharedExtents::Yes);
    let mut x = vec![0u8; B as usize];
    let pages = src.page_region("pages").unwrap();
    pages.read(pages.pos(5 * B).unwrap(), &mut x).unwrap();
    assert!(x.iter().all(|&b| b == 0xAB), "the source's page kept");
}

/// A shared copy's target (row 7): its writable open finds the sharing,
/// an allocating layer (flush-required). A write into a shared block on a
/// full device allocates and fails (`ENOSPC`): its durability unknown,
/// the store poisoned. Reopened with room, a durable write there survives
/// a crash that loses every write not flushed, the source's bytes beside
/// it kept.
#[test]
fn test_a_shared_copy_s_target_is_an_allocating_layer() {
    let p = world_with(SimConfig::volatile(60));
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!(r.shared_bytes, shareable(&r));
    let dst = Store::open(p.clone(), Path::new(TO), opts(2)).unwrap();
    let rep = dst.report();
    assert_eq!(rep.shared(), SharedExtents::Yes);
    assert_eq!(rep.decision.class, DurabilityClass::FlushRequired);
    assert!(
        rep.decision.reasons.contains(Reason::AllocatingLayer),
        "{rep}"
    );
    let pages = dst.page_region("pages").unwrap();
    let used = p.with_world(|w| w.allocated_bytes());
    p.with_world(|w| w.faults_mut().capacity = Some(used));
    let e = pages
        .write_durable(pages.pos(6 * B).unwrap(), &[0xEE; B as usize])
        .unwrap_err();
    let enospc = |raw: Option<store_io_core::error::OsError>| raw.is_some_and(|o| o.code == 28);
    assert!(
        matches!(e, Error::DurabilityUnknown { op: Op::Write, raw, .. } if enospc(raw)),
        "{e:?}"
    );
    let first = dst.poisoned().expect("poisoned");
    assert!(
        first.op == Some(Op::Write) && enospc(first.raw),
        "{first:?}"
    );
    drop((pages, dst));
    p.with_world(|w| w.faults_mut().capacity = None);
    let dst = Store::open(p.clone(), Path::new(TO), opts(2)).unwrap();
    let pages = dst.page_region("pages").unwrap();
    pages
        .write_durable(pages.pos(6 * B).unwrap(), &[0xEE; B as usize])
        .unwrap();
    drop((pages, dst));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let dst = Store::open_readonly(p.clone(), Path::new(TO), opts(2)).unwrap();
    let pages = dst.page_region("pages").unwrap();
    let mut x = vec![0u8; 2 * B as usize];
    pages.read(pages.pos(5 * B).unwrap(), &mut x).unwrap();
    assert!(
        x[..B as usize].iter().all(|&b| b == 0xAB),
        "the copied page"
    );
    assert!(
        x[B as usize..].iter().all(|&b| b == 0xEE),
        "the durable write"
    );
}

/// The source written after its shared copy: its next writable open finds
/// the sharing (flush-required); an overwrite there takes its block out of
/// the sharing, and a power cut keeps the new bytes (the model may report
/// the block shared again after it, never less); the copy reads
/// the data as it was copied. (The simulator keeps each file's bytes, so
/// the copy's are not at stake here: tests/clone.rs checks them on a real
/// file system.)
#[test]
fn test_the_source_written_after_its_copy_leaves_the_copy() {
    let p = world(5);
    let r = copy(&p, ShareBlocks::Require).unwrap();
    assert_eq!(r.shared_bytes, shareable(&r));
    let before = data(&same(&p), "pages", RegionKind::Page);
    let src = Store::open(p.clone(), Path::new(FROM), opts(2)).unwrap();
    assert_eq!(src.report().shared(), SharedExtents::Yes);
    assert_eq!(src.report().decision.class, DurabilityClass::FlushRequired);
    let container = |dir: &str| {
        p.with_world(|w| {
            let id = w.file_id(&PathBuf::from(dir), CONTAINER).unwrap();
            let len = w.media_of(&PathBuf::from(dir), CONTAINER).unwrap().len() as u64;
            w.shared_bytes_of(id, 0, len)
        })
    };
    let shared = container(FROM);
    assert_eq!(shared, r.shared_bytes);
    let pages = src.page_region("pages").unwrap();
    let _receipt = pages
        .write_durable(pages.pos(5 * B).unwrap(), &[0xCD; B as usize])
        .unwrap();
    assert_eq!(container(FROM), shared - B, "the overwrite's block");
    drop((pages, src));
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let to = Store::open_readonly(p.clone(), Path::new(TO), opts(2)).unwrap();
    let after = data(&to, "pages", RegionKind::Page);
    assert!(after == before);
    assert!(
        after[5 * B as usize..6 * B as usize]
            .iter()
            .all(|&x| x == 0xAB)
    );
    let src = Store::open_readonly(p.clone(), Path::new(FROM), opts(2)).unwrap();
    let mine = data(&src, "pages", RegionKind::Page);
    assert!(
        mine[5 * B as usize..6 * B as usize]
            .iter()
            .all(|&x| x == 0xCD)
    );
}

/// `Never` shares nothing on a file system that shares blocks; on one
/// that does not, `Prefer` writes everything and `Require` is refused
/// before anything is created (the platform tells no clone block).
#[test]
fn test_without_block_sharing_every_byte_is_written() {
    let p = world(2);
    let r = copy(&p, ShareBlocks::Never).unwrap();
    assert_eq!(r.shared_bytes, 0);
    assert_eq!(p.with_world(|w| w.clones()), 0);
    drop(same(&p));

    let p = world(3);
    p.with_world(|w| w.set_shared_blocks(false));
    let e = copy(&p, ShareBlocks::Require).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Unsupported {
                what: Capability::Clone,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(in_target(&p), (false, false));
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!(r.shared_bytes, 0);
    assert_eq!(in_target(&p), (true, false));
    drop(same(&p));
}

/// A source whose blocks are not exactly its acknowledged data is written
/// (`Prefer`) or refused before anything is created (`Require`): one not
/// closed cleanly, one of format 1.
#[test]
fn test_a_source_not_closed_cleanly_or_of_format_1_is_not_shared() {
    let p = SimPlatform::new(SimConfig::power_safe(4));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = source(&p, 2);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    drop(s);
    let src = Store::open_readonly(p.clone(), Path::new(FROM), opts(2)).unwrap();
    assert!(!src.report().metadata.clean_close);
    drop(src);
    let e = copy(&p, ShareBlocks::Require).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NotReady,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(in_target(&p), (false, false), "nothing created");
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!((r.shared_bytes, p.with_world(|w| w.clones())), (0, 0));
    drop(same(&p));

    let p = SimPlatform::new(SimConfig::power_safe(5));
    p.with_world(|w| w.set_shared_blocks(true));
    drop(source(&p, 1));
    let e = copy(&p, ShareBlocks::Require).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NotReady,
                ..
            }
        ),
        "{e:?}"
    );
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!((r.shared_bytes, r.source_format), (0, 1));
    assert_eq!(p.with_world(|w| w.clones()), 0);
}

/// Refused (`Require`) or written (`Prefer`): a target on another device,
/// a clone block the store's block is not whole ones of, a platform that
/// does not tell its clone block, one that tells it but has no range
/// clone (refused at the first). A clone block equal to the store's block
/// shares.
#[test]
fn test_another_volume_or_an_unknown_or_larger_clone_block_is_not_shared() {
    let cases: [Case; 4] = [
        ("another device", |p| p.with_world(|w| w.place(TO, 1))),
        ("a larger clone block", |p| {
            p.with_world(|w| w.set_clone_block(Some(2 * B)));
        }),
        ("no clone block", |p| {
            p.with_world(|w| w.set_clone_block(None));
        }),
        ("a clone block but no range clone", |p| {
            p.with_world(|w| {
                w.set_clone_block(Some(B));
                w.set_shared_blocks(false);
            });
        }),
    ];
    for (i, (what, set)) in cases.into_iter().enumerate() {
        let cfg = SimConfig::power_safe(10 + i as u64).with_device(DeviceKind::PowerSafe);
        let p = world_with(cfg);
        set(&p);
        let e = copy(&p, ShareBlocks::Require).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Unsupported {
                    what: Capability::Clone,
                    ..
                }
            ),
            "{what}: {e:?}"
        );
        let r = copy(&p, ShareBlocks::Prefer).unwrap();
        assert_eq!(r.shared_bytes, 0, "{what}");
        assert_eq!(p.with_world(|w| w.clones()), 0, "{what}");
        drop(same(&p));
    }
    let p = world(13);
    p.with_world(|w| w.set_clone_block(Some(B)));
    let r = copy(&p, ShareBlocks::Require).unwrap();
    assert_eq!(r.shared_bytes, shareable(&r));
}

/// A case: what it is, and how it sets the world up.
type Case = (&'static str, fn(&SimPlatform));
/// A clone's failure code, and whether an error is the copy's for it.
type Failure = (i32, fn(&Error) -> bool);

/// The container's length in `dir`.
fn container_len(p: &SimPlatform, dir: &str) -> u64 {
    let d = p.open_dir(Path::new(dir), false).unwrap();
    let f = p
        .open_file(&d, &FileName::new(CONTAINER).unwrap(), FileMode::ReadOnly)
        .unwrap();
    p.size(&f).unwrap()
}

/// The first clone is refused (no block sharing, `EOPNOTSUPP`; these two
/// files cannot share, `EINVAL` or `EPERM`): `Prefer` writes the copy
/// instead, trying no other clone, the placement given back (the target
/// laid out as a written copy's); `Require` is refused. A clone after the
/// first that finds no sharing, or one that fails (`EINVAL` included),
/// fails the copy, leaving no store under the target name.
#[test]
fn test_a_clone_that_finds_no_sharing_or_fails() {
    const EOPNOTSUPP: i32 = 95;
    const EINVAL: i32 = 22;
    const EPERM: i32 = 1;
    let written = world(20);
    copy(&written, ShareBlocks::Never).unwrap();
    for code in [EOPNOTSUPP, EINVAL, EPERM] {
        let p = world(20);
        p.with_world(|w| w.set_clone_error(Some((0, code))));
        let e = copy(&p, ShareBlocks::Require).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Unsupported {
                    what: Capability::Clone,
                    ..
                }
            ),
            "{code}: {e:?}"
        );
        let before = p.with_world(|w| w.clone_calls());
        let r = copy(&p, ShareBlocks::Prefer).unwrap();
        assert_eq!(p.with_world(|w| w.clone_calls()) - before, 1, "{code}");
        assert_eq!(r.shared_bytes, 0, "{code}");
        assert_eq!(container_len(&p, TO), container_len(&written, TO), "{code}");
        drop(same(&p));
    }

    // Not at the first clone: the copy fails, whatever it prefers.
    let failures: [Failure; 4] = [
        (EOPNOTSUPP, |e| {
            matches!(
                e,
                Error::Unsupported {
                    what: Capability::Clone,
                    ..
                }
            )
        }),
        (5, |e| matches!(e, Error::Io { op: Op::Clone, .. })),
        (EINVAL, |e| matches!(e, Error::Io { op: Op::Clone, .. })),
        (28, |e| matches!(e, Error::NoSpace { .. })),
    ];
    for (i, (code, want)) in failures.into_iter().enumerate() {
        let p = world(21 + i as u64);
        p.with_world(|w| w.set_clone_error(Some((2, code))));
        let e = copy(&p, ShareBlocks::Prefer).unwrap_err();
        assert!(want(&e), "{code}: {e:?}");
        assert!(!in_target(&p).0, "{code}");
        p.with_world(|w| w.set_clone_error(None));
        let r = copy(&p, ShareBlocks::Prefer).unwrap();
        assert_eq!(r.shared_bytes, shareable(&r), "{code}");
        drop(same(&p));
    }
}

/// Punches the hole of a block in the closed source's container where it
/// holds a block of `byte` (a sparse-aware restore's hole).
fn punch_block_of(p: &SimPlatform, byte: u8) {
    let at = p.with_world(|w| {
        let media = w.media_of(&PathBuf::from(FROM), CONTAINER).unwrap();
        media
            .chunks(B as usize)
            .position(|c| c.iter().all(|&x| x == byte))
            .unwrap() as u64
            * B
    });
    let d = p.open_dir(Path::new(FROM), false).unwrap();
    let f = p
        .open_file(&d, &FileName::new(CONTAINER).unwrap(), FileMode::ReadWrite)
        .unwrap();
    p.release_range(&f, at, B, ReleaseHow::Deallocate).unwrap();
    p.flush_all(&f).unwrap();
}

/// A region whose source data holds a hole is written (`Prefer`), every
/// other region still shared; `Require` is refused naming it.
#[test]
fn test_a_region_whose_source_holds_a_hole_is_written() {
    let p = world(40);
    punch_block_of(&p, 0xAB);
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!(r.shared_bytes, shareable(&r) - 32 * B);
    assert_eq!(p.with_world(|w| w.clones()), 6);
    drop(same(&p));

    let p = world(41);
    punch_block_of(&p, 0xAB);
    let e = copy(&p, ShareBlocks::Require).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NotReady,
                ref ctx,
            } if ctx.region.is_some()
        ),
        "{e:?}"
    );
}

/// A source of one page region a block longer than a clone piece (16
/// MiB), its last block written: closed, in a world whose file system
/// shares blocks.
fn long_source(seed: u64) -> SimPlatform {
    let p = SimPlatform::new(SimConfig::power_safe(seed));
    p.with_world(|w| w.set_shared_blocks(true));
    let s = Store::create(p.clone(), Path::new(FROM), opts(2)).unwrap();
    let r = s.provision_page_region("long", (16 << 20) + B).unwrap();
    r.write_durable(r.pos(16 << 20).unwrap(), &[6; B as usize])
        .unwrap();
    drop((r, s));
    p
}

/// A run longer than a clone piece is cloned in pieces (16 MiB, then the
/// rest); a second piece that finds no block sharing fails the copy (the
/// first is already shared into the region's place, which is never given
/// back to a fill).
#[test]
fn test_a_long_run_is_cloned_in_pieces() {
    const EOPNOTSUPP: i32 = 95;
    let p = long_source(30);
    let r = copy(&p, ShareBlocks::Prefer).unwrap();
    assert_eq!(r.shared_bytes, (16 << 20) + B);
    assert_eq!(p.with_world(|w| w.clones()), 2);
    drop(same(&p));

    let p = long_source(31);
    p.with_world(|w| w.set_clone_error(Some((1, EOPNOTSUPP))));
    let e = copy(&p, ShareBlocks::Prefer).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Unsupported {
                what: Capability::Clone,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(!in_target(&p).0);
}
