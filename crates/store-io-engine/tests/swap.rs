//! Copy-and-swap's swap (`swap_into`, R5.7, V8c2), on the simulator: a copy
//! put in its source's place; every change to either store since the copy
//! refused, with nothing moved; the holders that lock it out; a missing,
//! damaged or lossy stamp; another device; and a power cut at every step,
//! after which the same call finishes.

#![allow(clippy::unwrap_used, clippy::expect_used, unused_results, missing_docs)]

mod format2_util;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use format2_util::*;
use store_io_buf::{BufPool, PoolConfig};
use store_io_core::class::Reason;
use store_io_core::decide::{SyncedFolders, Trust};
use store_io_core::error::{
    Capability, CorruptionKind, Error, Named, NotWrittenCause, Op, OsError, OsErrorSource,
};
use store_io_core::evidence::SyncProgram;
use store_io_engine::{
    CONTAINER, COPY_LOCK, COPY_UNPROVED, CopyOptions, CopyReport, SWAP_LOCK, SWAPPING, Store,
    SwapOptions, SwapReport, VerifyOptions, copy_store, swap_into, verify_copy,
};
use store_io_format::slot::FORMAT_1;
use store_io_format::stamp::{self, Losses, OtherSlot, SourceStamp};
use store_io_platform::{CompletionBuf, FileMode, FileName, IoOp, Platform, Queue, QueueConfig};
use store_io_sim::{CrashMode, DeviceKind, DriveHealth, SimConfig, SimPlatform};

const B: u64 = 4096;
/// The copy's directory (the source is in `DIR`).
const TO: &str = "/copy";

fn copy(p: &SimPlatform) -> CopyReport {
    copy_store(
        p.clone(),
        Path::new(DIR),
        Path::new(TO),
        CopyOptions::default().with_store(opts()),
    )
    .unwrap()
}

fn swap(p: &SimPlatform, expect: Option<&CopyReport>, accept: bool) -> Result<SwapReport, Error> {
    let mut opts = SwapOptions::default().with_accept_losses(accept);
    opts.expect = expect.cloned();
    swap_into(p.clone(), Path::new(TO), Path::new(DIR), opts)
}

/// A source store in `DIR`: a page region with a page written, a slot
/// with an object.
fn source(p: &SimPlatform) -> Store<SimPlatform> {
    source_in(p, DIR)
}

/// The same store in `dir` (its own volume id, the same volume record
/// otherwise).
fn source_in(p: &SimPlatform, dir: &str) -> Store<SimPlatform> {
    let s = Store::create(p.clone(), Path::new(dir), opts()).unwrap();
    let pages = s.provision_page_region("pages", 8 * B).unwrap();
    let _receipt = pages
        .write_durable(pages.pos(B).unwrap(), &[0xAB; B as usize])
        .unwrap();
    drop(pages);
    let _receipt = s.provision_slot("manifest").unwrap().commit(b"m").unwrap();
    s
}

fn has(p: &SimPlatform, dir: &str, name: &str) -> bool {
    p.with_world(|w| w.media_of(&PathBuf::from(dir), name).is_some())
}

fn file_id(p: &SimPlatform, dir: &str) -> Option<store_io_sim::FileId> {
    p.with_world(|w| w.file_id(&PathBuf::from(dir), CONTAINER))
}

/// The volume id of the store in `dir`, from its first volume slot's
/// header.
fn volume_in(p: &SimPlatform, dir: &str) -> [u8; 16] {
    media_in(p, dir)[32..48].try_into().unwrap()
}

fn stamp_in(p: &SimPlatform) -> SourceStamp {
    let bytes = p.with_world(|w| {
        w.media_of(&PathBuf::from(TO), stamp::FILE_NAME)
            .expect("a stamp")
            .to_vec()
    });
    stamp::decode(&bytes).unwrap()
}

/// Writes `bytes` (padded to whole 4 KiB blocks, then cut to their
/// length) as the whole of `name` in `dir`, creating it first if asked;
/// durably, its directory synced.
fn write_file(p: &SimPlatform, dir: &str, name: &str, bytes: &[u8], create: bool) {
    let d = p.open_dir(Path::new(dir), false).unwrap();
    let n = FileName::new(name).unwrap();
    let file = if create {
        p.create_file(&d, &n).unwrap()
    } else {
        p.open_file(&d, &n, FileMode::ReadWrite).unwrap()
    };
    let pool = BufPool::new(&PoolConfig::uniform(4096, 4096, 4096, 1)).unwrap();
    let mut q = p.queue(QueueConfig::default()).unwrap();
    for (i, chunk) in bytes.chunks(4096).enumerate() {
        let mut buf = pool.take(4096).unwrap();
        buf.as_mut_slice().fill(0);
        buf.as_mut_slice()[..chunk.len()].copy_from_slice(chunk);
        q.submit(
            IoOp::Write {
                file: &file,
                offset: (i * 4096) as u64,
                buf,
                dsync: false,
            },
            1,
        )
        .unwrap();
        let mut out = CompletionBuf::with_capacity(1);
        q.wait(1, &mut out).unwrap();
        assert_eq!(out.drain().next().unwrap().result, Ok(4096));
    }
    p.set_len(&file, bytes.len() as u64).unwrap();
    p.flush_all(&file).unwrap();
    p.sync_dir(&d).unwrap();
}

/// Replaces the copy's stamp with `bytes`.
fn put_stamp(p: &SimPlatform, bytes: &[u8]) {
    write_file(p, TO, stamp::FILE_NAME, bytes, false);
}

/// Renames `from` in `from_dir` over the container in `to_dir`, durably.
fn rename_over(p: &SimPlatform, from_dir: &str, from: &str, to_dir: &str) {
    let (fd, td) = (
        p.open_dir(Path::new(from_dir), false).unwrap(),
        p.open_dir(Path::new(to_dir), false).unwrap(),
    );
    let (f, c) = (
        FileName::new(from).unwrap(),
        FileName::new(CONTAINER).unwrap(),
    );
    let file = p.open_file(&fd, &f, FileMode::ReadWrite).unwrap();
    p.rename_across(&fd, &f, &td, &c, &file).unwrap().unwrap();
    p.sync_dir(&td).unwrap();
    p.sync_dir(&fd).unwrap();
}

/// The swapped store in `DIR`: the copy's volume id, the source's page
/// and object; the copy's directory holds no store and no stamp.
fn assert_swapped(p: &SimPlatform, copy_volume: [u8; 16]) {
    assert_eq!(volume_in(p, DIR), copy_volume);
    assert!(!has(p, TO, CONTAINER), "the copy's name gone");
    assert!(!has(p, TO, stamp::FILE_NAME), "the stamp gone");
    let s = open(p);
    let pages = s.page_region("pages").unwrap();
    let mut got = vec![0u8; B as usize];
    pages.read(pages.pos(B).unwrap(), &mut got).unwrap();
    assert!(got.iter().all(|&b| b == 0xAB), "the page");
    assert_eq!(s.slot("manifest").unwrap().read().unwrap().unwrap(), b"m");
}

/// Nothing moved: the source in `DIR` with its own volume id, the copy and
/// its stamp in `TO`.
fn assert_unmoved(p: &SimPlatform, source_volume: [u8; 16]) {
    assert_eq!(volume_in(p, DIR), source_volume);
    assert!(has(p, TO, CONTAINER));
    assert!(has(p, TO, stamp::FILE_NAME));
}

fn changed(e: &Error) -> bool {
    matches!(
        e,
        Error::NotWritten {
            cause: NotWrittenCause::SourceChanged,
            ..
        }
    )
}

/// A swap of a whole copy: the copy's store under the source's name, durable
/// at once (a power loss after the call leaves it), the copy's directory
/// empty of both; a reader of the old store keeps reading it; the report
/// expected matches; run again, there is no stamp.
#[test]
fn test_a_swap_puts_the_copy_in_the_source_place() {
    let p = SimPlatform::new(SimConfig::volatile(8201));
    drop(source(&p));
    let report = copy(&p);
    let st = stamp_in(&p);
    let reader = Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap();
    let syncs = p.with_world(|w| w.dir_syncs());
    let r = swap(&p, Some(&report), false).unwrap();
    // The source's directory, the copy's, the copy's again after the stamp.
    assert_eq!(p.with_world(|w| w.dir_syncs()) - syncs, 3);
    assert_eq!(r.losses, Losses::default());
    assert!(!r.resumed);
    // The old store's reader reads what it opened.
    let pages = reader.page_region("pages").unwrap();
    let mut got = vec![0u8; B as usize];
    pages.read(pages.pos(B).unwrap(), &mut got).unwrap();
    assert!(got.iter().all(|&b| b == 0xAB));
    drop(pages);
    drop(reader);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_swapped(&p, st.copy_volume);
    assert_ne!(st.copy_volume, st.source_volume);
    let e = swap(&p, None, false).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NoStamp,
                ..
            }
        ),
        "{e:?}"
    );
}

/// A format-1 source (never clean, `meta_seq` 0) is swapped for its
/// format-2 copy.
#[test]
fn test_a_format_1_source_is_swapped() {
    let p = SimPlatform::new(SimConfig::volatile(8202));
    let s = Store::create(
        p.clone(),
        Path::new(DIR),
        opts().with_container_format(FORMAT_1),
    )
    .unwrap();
    let _receipt = s.provision_slot("manifest").unwrap().commit(b"m").unwrap();
    drop(s);
    copy(&p);
    let st = stamp_in(&p);
    swap(&p, None, false).unwrap();
    assert_eq!(volume_in(&p, DIR), st.copy_volume);
    let s = open(&p);
    assert_eq!(s.slot("manifest").unwrap().read().unwrap().unwrap(), b"m");
}

/// A source whose other volume slot was never written (a crash before its
/// first close) is swapped; one whose other slot is damaged is refused
/// `SourceChanged` (a writer's newer slot that failed to read would leave
/// it so: FORMAT Part IV), and one writable open heals it, after which a
/// new copy swaps.
#[test]
fn test_a_source_with_its_other_slot_blank_or_damaged() {
    let p = SimPlatform::new(SimConfig::volatile(8203));
    crash_open(&p, source(&p));
    copy(&p);
    let st = stamp_in(&p);
    assert_eq!(st.source_other, OtherSlot::Blank);
    swap(&p, None, false).unwrap();
    assert_swapped(&p, st.copy_volume);

    let p = SimPlatform::new(SimConfig::volatile(8204));
    drop(source(&p));
    // The winner is slot B (closed); slot A's payload torn.
    let mut block = media_in(&p, DIR)[..B as usize].to_vec();
    block[150..160].fill(0x5A);
    put(&p, 0, &block);
    copy(&p);
    let st = stamp_in(&p);
    assert_eq!(st.source_other, OtherSlot::Damaged);
    assert!(changed(&swap(&p, None, false).unwrap_err()));
    assert_unmoved(&p, st.source_volume);
    // Healed by a writable open; the old copy is stale, a new one swaps.
    drop(open(&p));
    assert!(changed(&swap(&p, None, false).unwrap_err()));
    let d = p.open_dir(Path::new(TO), false).unwrap();
    for n in [CONTAINER, stamp::FILE_NAME] {
        p.unlink(&d, &FileName::new(n).unwrap()).unwrap();
    }
    p.sync_dir(&d).unwrap();
    copy(&p);
    let st = stamp_in(&p);
    assert!(matches!(st.source_other, OtherSlot::Valid { .. }));
    swap(&p, None, false).unwrap();
    assert_swapped(&p, st.copy_volume);
}

/// Each change to either store since the copy, refused with nothing moved:
/// the source opened for writing, the copy opened for writing, another
/// store under the source's name, the copy's name gone (a store of another
/// volume under the source's).
#[test]
fn test_a_changed_store_is_refused_and_nothing_moves() {
    for case in 0..4u64 {
        let p = SimPlatform::new(SimConfig::volatile(8210 + case));
        drop(source(&p));
        copy(&p);
        match case {
            0 => drop(open(&p)),
            1 => drop(Store::open(p.clone(), Path::new(TO), opts()).unwrap()),
            2 => {
                let d = p.open_dir(Path::new(DIR), false).unwrap();
                p.unlink(&d, &FileName::new(CONTAINER).unwrap()).unwrap();
                drop(source(&p));
            }
            _ => {
                let d = p.open_dir(Path::new(TO), false).unwrap();
                p.unlink(&d, &FileName::new(CONTAINER).unwrap()).unwrap();
                p.sync_dir(&d).unwrap();
            }
        }
        let before = volume_in(&p, DIR);
        let e = swap(&p, None, false).unwrap_err();
        assert!(changed(&e), "case {case}: {e:?}");
        assert_eq!(volume_in(&p, DIR), before, "case {case}");
        assert!(has(&p, TO, stamp::FILE_NAME), "case {case}");
        assert_eq!(has(&p, TO, CONTAINER), case != 3, "case {case}");
    }
}

/// Who locks a swap out: a writer of the source, a writer or a reader of
/// the copy, another swap into the source, a copy into the copy's
/// directory. Nothing moves; once they let go, the swap runs.
#[test]
fn test_holders_lock_the_swap_out() {
    let p = SimPlatform::new(SimConfig::volatile(8220));
    drop(source(&p));
    copy(&p);
    let st = stamp_in(&p);
    let locked = |p: &SimPlatform| {
        let e = swap(p, None, false).unwrap_err();
        assert!(matches!(e, Error::Locked), "{e:?}");
        assert_unmoved(p, st.source_volume);
    };
    // A writer of the source, without writing (its open is the change, and
    // the lock comes first).
    let w = open(&p);
    locked(&p);
    p.with_world(|w| w.cut_power());
    drop(w);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    let p = SimPlatform::new(SimConfig::volatile(8221));
    drop(source(&p));
    copy(&p);
    let st = stamp_in(&p);
    let locked = |p: &SimPlatform| {
        let e = swap(p, None, false).unwrap_err();
        assert!(matches!(e, Error::Locked), "{e:?}");
        assert_unmoved(p, st.source_volume);
    };
    let r = Store::open_readonly(p.clone(), Path::new(TO), opts()).unwrap();
    locked(&p);
    drop(r);
    for (dir, lock) in [(DIR, SWAP_LOCK), (TO, COPY_LOCK)] {
        let d = p.open_dir(Path::new(dir), false).unwrap();
        let n = FileName::new(lock).unwrap();
        let f = match p.create_file(&d, &n) {
            Ok(f) => f,
            Err(_) => p.open_file(&d, &n, FileMode::ReadWrite).unwrap(),
        };
        let held = p.lock_exclusive(&f).unwrap();
        locked(&p);
        drop(held);
    }
    swap(&p, None, false).unwrap();
    assert_swapped(&p, st.copy_volume);
}

/// The copy's lock held by the swap (row 13): from the moment it takes
/// it (a lock probe at the swap's next lock, the source's) neither a
/// writable nor a read-only open of the copy gets in (`Locked`), and the
/// swap then runs.
#[test]
fn test_the_swap_holds_the_copy_s_lock_against_opens() {
    let p = SimPlatform::new(SimConfig::volatile(8222));
    drop(source(&p));
    copy(&p);
    let st = stamp_in(&p);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let (q, out) = (p.clone(), Arc::clone(&seen));
    p.with_world(|w| {
        w.set_lock_probe(Some(Arc::new(move || {
            // The swap lock, the copy lock, the copy's, then the source's:
            // the copy's is held now.
            if calls.fetch_add(1, Ordering::SeqCst) == 3 {
                let rw = Store::open(q.clone(), Path::new(TO), opts()).map(drop);
                let ro = Store::open_readonly(q.clone(), Path::new(TO), opts()).map(drop);
                out.lock().unwrap().push((rw, ro));
            }
        })));
    });
    let r = swap(&p, None, false);
    p.with_world(|w| w.set_lock_probe(None));
    let seen = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(seen.len(), 1, "the probe never ran at the source's lock");
    let (rw, ro) = &seen[0];
    assert!(matches!(rw, Err(Error::Locked)), "{rw:?}");
    assert!(matches!(ro, Err(Error::Locked)), "{ro:?}");
    r.unwrap();
    assert_swapped(&p, st.copy_volume);
}

/// The stamp: none (`NoStamp`), cut short or damaged (`Corruption`), with
/// nothing moved; and the directories missing, or neither holding a store
/// (`NotFound`).
#[test]
fn test_a_missing_or_damaged_stamp_and_missing_stores() {
    let not_found = |e: Error| {
        matches!(
            e,
            Error::NotFound {
                what: Named::Store,
                ..
            }
        )
    };
    let p = SimPlatform::new(SimConfig::volatile(8230));
    assert!(not_found(swap(&p, None, false).unwrap_err()));
    drop(source(&p));
    assert!(not_found(swap(&p, None, false).unwrap_err()), "no copy dir");
    let p = SimPlatform::new(SimConfig::volatile(8231));
    drop(source(&p));
    copy(&p);
    let st = stamp_in(&p);
    let good = st.encode().unwrap();
    let corrupt = |e: Error| {
        matches!(
            e,
            Error::Corruption {
                kind: CorruptionKind::Metadata,
                ..
            }
        )
    };
    put_stamp(&p, &good[..stamp::LEN - 1]);
    let e = swap(&p, None, false).unwrap_err();
    assert!(corrupt(e.clone()), "short: {e:?}");
    for len in [stamp::LEN + 1, 8192] {
        let mut long = good.to_vec();
        long.resize(len, 0);
        put_stamp(&p, &long);
        let e = swap(&p, None, false).unwrap_err();
        assert!(corrupt(e.clone()), "{len} bytes: {e:?}");
    }
    let mut bad = good;
    bad[40] ^= 1;
    put_stamp(&p, &bad);
    let e = swap(&p, None, false).unwrap_err();
    assert!(corrupt(e.clone()), "damaged: {e:?}");
    assert_unmoved(&p, st.source_volume);
    let d = p.open_dir(Path::new(TO), false).unwrap();
    p.unlink(&d, &FileName::new(stamp::FILE_NAME).unwrap())
        .unwrap();
    let e = swap(&p, None, false).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::NoStamp,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(volume_in(&p, DIR), st.source_volume);
    // Neither name holds a store.
    put_stamp_new(&p, &good);
    let d = p.open_dir(Path::new(TO), false).unwrap();
    p.unlink(&d, &FileName::new(CONTAINER).unwrap()).unwrap();
    let d = p.open_dir(Path::new(DIR), false).unwrap();
    p.unlink(&d, &FileName::new(CONTAINER).unwrap()).unwrap();
    assert!(not_found(swap(&p, None, false).unwrap_err()), "neither");
}

/// Creates the stamp again with `bytes`.
fn put_stamp_new(p: &SimPlatform, bytes: &[u8]) {
    write_file(p, TO, stamp::FILE_NAME, bytes, true);
}

/// Losses: a copy whose stamp records any is refused `LossyCopy` unless
/// they are accepted, and returned; the report of a copy without them is
/// `SourceChanged`.
#[test]
fn test_losses_are_swapped_in_only_when_accepted() {
    let p = SimPlatform::new(SimConfig::volatile(8240));
    drop(source(&p));
    let report = copy(&p);
    let mut st = stamp_in(&p);
    st.losses.lost_pages = 1;
    put_stamp(&p, &st.encode().unwrap());
    let e = swap(&p, None, false).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::LossyCopy,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(changed(&swap(&p, Some(&report), true).unwrap_err()));
    assert_unmoved(&p, st.source_volume);
    let r = swap(&p, None, true).unwrap();
    assert_eq!(r.losses.lost_pages, 1);
    assert_eq!(volume_in(&p, DIR), st.copy_volume);
}

/// `expect` is the report of the copy being swapped in: that of another
/// copy of the same source, as whole as this one, is `SourceChanged`, and
/// nothing moves.
#[test]
fn test_another_copy_s_report_is_refused() {
    let p = SimPlatform::new(SimConfig::volatile(8241));
    drop(source(&p));
    let report = copy(&p);
    let st = stamp_in(&p);
    let opts = CopyOptions::default().with_store(opts());
    let other = copy_store(p.clone(), Path::new(DIR), Path::new("/other"), opts).unwrap();
    assert_eq!(other.losses(), report.losses());
    assert_ne!(other, report);
    assert!(changed(&swap(&p, Some(&other), false).unwrap_err()));
    assert_unmoved(&p, st.source_volume);
    swap(&p, Some(&report), false).unwrap();
    assert_swapped(&p, st.copy_volume);
}

/// A copy on another device than its source: `Unsupported(Platform)`,
/// nothing moved.
#[test]
fn test_another_device_is_unsupported() {
    let p = SimPlatform::new(SimConfig::volatile(8250).with_device(DeviceKind::VolatileCache));
    p.with_world(|w| w.place(TO, 1));
    drop(source(&p));
    copy(&p);
    let st = stamp_in(&p);
    let e = swap(&p, None, false).unwrap_err();
    assert!(
        matches!(
            e,
            Error::Unsupported {
                what: Capability::Platform,
                ..
            }
        ),
        "{e:?}"
    );
    assert_unmoved(&p, st.source_volume);
}

/// A power cut at every step of a swap, then the same call: it finishes
/// (the old store, or the new one, or the one file under both names, or
/// the stamp left behind), and the swapped store is whole. Both the rename
/// already made and the one file under both names are reached.
#[test]
fn test_a_power_cut_at_any_step_then_the_swap_again_finishes() {
    let (mut both, mut renamed) = (false, false);
    let mut k = 1u64;
    loop {
        let p = SimPlatform::new(SimConfig::volatile(8260 + k));
        drop(source(&p));
        copy(&p);
        let st = stamp_in(&p);
        let steps = Arc::new(AtomicU64::new(0));
        let s2 = steps.clone();
        p.with_world(|w| {
            w.set_step_probe(Some(Arc::new(move || {
                s2.fetch_add(1, Ordering::SeqCst) + 1 == k
            })));
        });
        let r = swap(&p, None, false);
        p.with_world(|w| {
            w.set_step_probe(None);
            w.crash(&CrashMode::LoseAll);
        });
        if let Ok(r) = r {
            assert!(!r.resumed);
            assert_swapped(&p, st.copy_volume);
            break;
        }
        let moved = match (file_id(&p, TO), file_id(&p, DIR)) {
            (Some(c), Some(s)) if c == s => {
                both = true;
                true
            }
            (None, Some(_)) => {
                renamed = true;
                true
            }
            (Some(_), Some(_)) => {
                assert_unmoved(&p, st.source_volume);
                false
            }
            other => panic!("step {k}: {other:?}"),
        };
        let again = swap(&p, None, false).unwrap();
        assert_eq!(again.resumed, moved, "step {k}");
        assert_swapped(&p, st.copy_volume);
        k += 1;
        assert!(k < 100, "a swap never finished");
    }
    assert!(both && renamed, "both names {both}, renamed {renamed}");
}

/// The same where a rename over a file is two changes of a journal
/// (`SimConfig::journaled_names`), with every number of the changes kept:
/// between the two there is no store under the source's name, and an open
/// and a create say why instead of `NotFound` and a new, empty store. The
/// swap run again finishes.
#[test]
fn test_a_swap_cut_between_the_steps_of_its_rename_is_told_and_finished() {
    let (mut k, mut done, mut between) = (1u64, false, 0);
    while !done {
        let mut kept = 0;
        loop {
            // Made anew: a fork has volumes of its own, which the stamp
            // would not know.
            let p = SimPlatform::new(SimConfig {
                journaled_names: true,
                ..SimConfig::volatile(8265)
            });
            drop(source(&p));
            copy(&p);
            let st = stamp_in(&p);
            let steps = Arc::new(AtomicU64::new(0));
            p.with_world(|w| {
                w.set_step_probe(Some(Arc::new(move || {
                    steps.fetch_add(1, Ordering::SeqCst) + 1 == k
                })));
            });
            done = swap(&p, None, false).is_ok();
            let all = p.with_world(|w| {
                w.set_step_probe(None);
                let all = w.unsynced_names();
                w.keep_names(kept);
                w.crash(&CrashMode::LoseAll);
                all
            });
            let at = format!("step {k}, {kept} of {all} kept");
            if file_id(&p, DIR).is_none() {
                between += 1;
                let unfinished = |r: Result<Store<SimPlatform>, Error>| {
                    matches!(
                        r,
                        Err(Error::NotWritten {
                            cause: NotWrittenCause::SwapUnfinished,
                            ..
                        })
                    )
                };
                let dir = Path::new(DIR);
                assert!(unfinished(Store::open(p.clone(), dir, opts())), "{at}");
                assert!(
                    unfinished(Store::open_readonly(p.clone(), dir, opts())),
                    "{at}"
                );
                assert!(unfinished(Store::create(p.clone(), dir, opts())), "{at}");
                assert!(file_id(&p, DIR).is_none(), "{at}: nothing made");
            }
            if !done || has(&p, TO, stamp::FILE_NAME) {
                match swap(&p, None, false) {
                    Ok(_) => {}
                    Err(e) => assert!(
                        matches!(
                            e,
                            Error::NotWritten {
                                cause: NotWrittenCause::NoStamp,
                                ..
                            }
                        ),
                        "{at}: {e:?}"
                    ),
                }
            }
            assert_swapped(&p, st.copy_volume);
            assert!(!has(&p, DIR, SWAPPING), "{at}");
            if kept == all {
                break;
            }
            kept += 1;
        }
        k += 1;
        assert!(k < 200, "a swap never finished");
    }
    assert!(between > 0, "no cut between the two changes of the rename");
}

/// A world as a swap cut between the steps of its rename leaves it: no store
/// in `DIR`, the mark there, the copy in `TO`.
fn between_steps(drive: SimConfig) -> SimPlatform {
    let p = SimPlatform::new(SimConfig {
        journaled_names: true,
        ..drive
    });
    drop(source(&p));
    copy(&p);
    write_file(&p, DIR, SWAPPING, &stamp_in(&p).encode().unwrap(), true);
    let dir = p.open_dir(Path::new(DIR), false).unwrap();
    p.unlink(&dir, &FileName::new(CONTAINER).unwrap()).unwrap();
    p
}

/// Between the steps the copy is the only store there is. One that somebody
/// wrote to since is swapped in as well, with what they wrote: nobody is
/// told to remove it.
#[test]
fn test_an_unfinished_swap_takes_a_copy_written_to_since() {
    let p = between_steps(SimConfig::volatile(8266));
    let s = Store::open(p.clone(), Path::new(TO), opts()).unwrap();
    let _receipt = s.slot("manifest").unwrap().commit(b"later").unwrap();
    drop(s);
    assert!(swap(&p, None, false).unwrap().resumed);
    assert!(!has(&p, TO, CONTAINER) && !has(&p, DIR, SWAPPING));
    let s = Store::open(p.clone(), Path::new(DIR), opts()).unwrap();
    assert_eq!(
        s.slot("manifest").unwrap().read().unwrap().unwrap(),
        b"later"
    );
}

/// A drive whose power-loss backup has failed: a swap onto it and a check of
/// a copy on it are refused before they change a name, as an open is, unless
/// the caller vouches for the drive. A swap that a crash cut is finished
/// there too, for its copy is the only store there is.
#[test]
fn test_a_failed_backup_is_asked_for_before_anything_changes() {
    let backup_fails = |p: &SimPlatform| {
        p.with_world(|w| {
            let now = w.writes();
            w.drive_health(0).backup_fails = Some(now);
        });
    };
    let refused = |e: Error| match e {
        Error::UnsafeDevice { reasons, .. } | Error::Unverified { reasons, .. } => {
            assert!(reasons.contains(Reason::BackupFailed), "{reasons:?}");
        }
        e => panic!("{e:?}"),
    };
    let check = |p: &SimPlatform, trust: Trust| {
        let mut o = VerifyOptions::default();
        o.store.trust = trust;
        verify_copy(p.clone(), Path::new(DIR), Path::new(TO), o)
    };
    let vouched = Trust::default().with_override_refusal(true);
    for journaled_names in [false, true] {
        let p = SimPlatform::new(SimConfig {
            journaled_names,
            ..SimConfig::power_safe(8271)
        });
        drop(source(&p));
        copy(&p);
        let st = stamp_in(&p);
        backup_fails(&p);
        refused(check(&p, Trust::default()).unwrap_err());
        assert!(!has(&p, TO, COPY_UNPROVED), "the check changed nothing");
        assert!(check(&p, vouched.clone()).unwrap().is_complete());
        refused(swap(&p, None, false).unwrap_err());
        assert_unmoved(&p, st.source_volume);
        assert!(!has(&p, DIR, SWAPPING), "the swap changed nothing");
        let o = SwapOptions::default().with_trust(vouched.clone());
        let r = swap_into(p.clone(), Path::new(TO), Path::new(DIR), o).unwrap();
        assert!(!r.resumed);
        // To look, on a drive that is well again.
        p.with_world(|w| *w.drive_health(0) = DriveHealth::default());
        assert_swapped(&p, st.copy_volume);
    }
    let p = between_steps(SimConfig::power_safe(8272));
    backup_fails(&p);
    assert!(swap(&p, None, false).unwrap().resumed);
}

/// A store that lives in a folder that a cloud program syncs is swapped as
/// any other; only who set `SyncedFolders::Refuse` is refused, with nothing
/// moved.
#[test]
fn test_only_the_strict_setting_refuses_a_swap_in_a_synced_folder() {
    let swap_with = |p: &SimPlatform, synced| {
        let o = SwapOptions::default().with_trust(Trust::default().with_synced_folders(synced));
        swap_into(p.clone(), Path::new(TO), Path::new(DIR), o)
    };
    for synced in [
        None,
        Some(SyncedFolders::NoNewStore),
        Some(SyncedFolders::Allow),
    ] {
        let p = SimPlatform::new(SimConfig::volatile(8273));
        let s = source(&p);
        let mut ev = s.report().evidence.clone();
        ev.fs.sync = SyncProgram::Found(None);
        drop(s);
        copy(&p);
        let st = stamp_in(&p);
        p.with_world(|w| w.set_evidence(Some(ev)));
        let e = swap_with(&p, SyncedFolders::Refuse).unwrap_err();
        assert!(
            matches!(
                e,
                Error::NotWritten {
                    cause: NotWrittenCause::SyncedFolder,
                    ..
                }
            ),
            "{e:?}"
        );
        assert_unmoved(&p, st.source_volume);
        assert!(!has(&p, DIR, SWAPPING), "the swap changed nothing");
        let done = match synced {
            None => swap(&p, None, false),
            Some(how) => swap_with(&p, how),
        };
        assert!(!done.unwrap().resumed);
        assert_swapped(&p, st.copy_volume);
    }
    // One cut short is finished, whatever the setting: the copy is the only
    // store there is.
    let p = between_steps(SimConfig::volatile(8274));
    let s = Store::open_readonly(p.clone(), Path::new(TO), opts()).unwrap();
    let mut ev = s.report().evidence.clone();
    ev.fs.sync = SyncProgram::Found(None);
    drop(s);
    p.with_world(|w| w.set_evidence(Some(ev)));
    assert!(swap_with(&p, SyncedFolders::Refuse).unwrap().resumed);
}

/// Another copy does not take the place, nor one given with another copy's
/// report: the store that swap was of would be told to go. Nothing moves,
/// and the right one is swapped in after.
#[test]
fn test_an_unfinished_swap_takes_no_other_copy() {
    const ELSEWHERE: &str = "/elsewhere";
    let p = between_steps(SimConfig::volatile(8268));
    let new = |dir: &str| drop(Store::create(p.clone(), Path::new(dir), opts()).unwrap());
    new("/third");
    let report = copy_store(
        p.clone(),
        Path::new("/third"),
        Path::new(ELSEWHERE),
        CopyOptions::default().with_store(opts()),
    )
    .unwrap();
    let unfinished = |r: Result<SwapReport, Error>| {
        matches!(
            r,
            Err(Error::NotWritten {
                cause: NotWrittenCause::SwapUnfinished,
                ..
            })
        )
    };
    let other = swap_into(
        p.clone(),
        Path::new(ELSEWHERE),
        Path::new(DIR),
        SwapOptions::default(),
    );
    assert!(unfinished(other));
    assert!(unfinished(swap(&p, Some(&report), false)));
    assert!(!has(&p, DIR, CONTAINER) && has(&p, ELSEWHERE, CONTAINER));
    assert!(swap(&p, None, false).unwrap().resumed);
}

/// A store made in the gap by a version that does not know the mark: the
/// copy still holds the data, so nobody is told to remove it, an open of
/// the new store leaves the mark, and with the new store moved away the swap
/// finishes.
#[test]
fn test_a_store_made_in_an_unfinished_swap_does_not_cost_the_copy() {
    let p = between_steps(SimConfig::volatile(8271));
    let dir = Path::new(DIR);
    let mark = stamp_in(&p).encode().unwrap();
    let d = p.open_dir(dir, false).unwrap();
    p.unlink(&d, &FileName::new(SWAPPING).unwrap()).unwrap();
    drop(Store::create(p.clone(), dir, opts()).unwrap());
    write_file(&p, DIR, SWAPPING, &mark, true);
    drop(Store::open(p.clone(), dir, opts()).unwrap());
    assert!(has(&p, DIR, SWAPPING), "the open took the mark");
    let e = swap(&p, None, false).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::SwapUnfinished,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(has(&p, TO, CONTAINER) && has(&p, DIR, CONTAINER));
    p.unlink(&d, &FileName::new(CONTAINER).unwrap()).unwrap();
    assert!(swap(&p, None, false).unwrap().resumed);
    assert!(!has(&p, DIR, SWAPPING));
    drop(Store::open(p.clone(), dir, opts()).unwrap());
}

/// A mark of an earlier swap, of another copy or not whole, is not in the
/// way of the next one while its store is there.
#[test]
fn test_a_swap_replaces_the_mark_of_an_earlier_one() {
    let p = SimPlatform::new(SimConfig {
        journaled_names: true,
        ..SimConfig::volatile(8269)
    });
    drop(source(&p));
    copy(&p);
    let st = stamp_in(&p);
    write_file(&p, DIR, SWAPPING, b"of no copy", true);
    assert!(!swap(&p, None, false).unwrap().resumed);
    // By the swap: `assert_swapped` opens the store, which removes one too.
    assert!(!has(&p, DIR, SWAPPING));
    assert_swapped(&p, st.copy_volume);
}

/// A rename refused leaves no mark, unless it is not known whether the copy
/// was renamed: then the mark stays, for the store may be gone.
#[test]
fn test_a_refused_swap_leaves_no_mark() {
    let raw = OsError {
        code: 32,
        source: OsErrorSource::Win32,
    };
    for known in [true, false] {
        let p = SimPlatform::new(SimConfig {
            journaled_names: true,
            ..SimConfig::volatile(8270)
        });
        drop(source(&p));
        copy(&p);
        p.with_world(|w| {
            w.set_refusals_known(known);
            w.set_refuse_name(Some((CONTAINER, raw)));
        });
        let e = swap(&p, None, false).unwrap_err();
        assert_eq!(matches!(e, Error::DurabilityUnknown { .. }), !known);
        // The name now, durable or not: beside a store it means nothing.
        let mark = p.with_world(|w| w.file_id(&PathBuf::from(DIR), SWAPPING).is_some());
        assert_eq!(mark, !known, "{e:?}");
        p.with_world(|w| w.set_refuse_name(None));
        assert!(!swap(&p, None, false).unwrap().resumed);
        assert!(!has(&p, DIR, SWAPPING));
    }
}

/// The mark a swap cut before its rename left beside the store goes with the
/// next writable open: that store moved away, a new one can be made there.
/// A read-only open changes nothing.
#[test]
fn test_a_writable_open_removes_the_mark_beside_its_store() {
    let p = SimPlatform::new(SimConfig {
        journaled_names: true,
        ..SimConfig::volatile(8267)
    });
    drop(source(&p));
    write_file(&p, DIR, SWAPPING, &[], true);
    // There is a store: no swap to finish is named.
    let e = Store::create(p.clone(), Path::new(DIR), opts()).unwrap_err();
    assert!(matches!(e, Error::AlreadyExists { .. }), "{e:?}");
    drop(Store::open_readonly(p.clone(), Path::new(DIR), opts()).unwrap());
    assert!(has(&p, DIR, SWAPPING));
    drop(Store::open(p.clone(), Path::new(DIR), opts()).unwrap());
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert!(!has(&p, DIR, SWAPPING));
}

/// What only one comparison sees, each refused with nothing moved: another
/// copy (of the same source, so the same volume slots) beside the stamp;
/// a file copy of the source under its name (another file identity, all
/// else the same); another store's bytes in the source's own file
/// (another volume id, the same file and volume slots); and a file renamed
/// over the source's name just before its lock (the file locked is not
/// the one the name holds).
#[test]
fn test_what_only_one_comparison_sees() {
    for case in 0..4u64 {
        let p = SimPlatform::new(SimConfig::volatile(8270 + case));
        drop(source(&p));
        copy(&p);
        let st = stamp_in(&p);
        match case {
            0 => {
                copy_store(
                    p.clone(),
                    Path::new(DIR),
                    Path::new("/copy2"),
                    CopyOptions::default().with_store(opts()),
                )
                .unwrap();
                rename_over(&p, "/copy2", CONTAINER, TO);
            }
            1 => {
                write_file(&p, DIR, "x", &media_in(&p, DIR), true);
                rename_over(&p, DIR, "x", DIR);
            }
            2 => {
                drop(source_in(&p, "/other"));
                write_file(&p, DIR, CONTAINER, &media_in(&p, "/other"), false);
                // Only the volume id differs from what the stamp records:
                // `/other`'s own copy stamps its volume record.
                copy_store(
                    p.clone(),
                    Path::new("/other"),
                    Path::new("/copy3"),
                    CopyOptions::default().with_store(opts()),
                )
                .unwrap();
                let bytes = p.with_world(|w| {
                    w.media_of(&PathBuf::from("/copy3"), stamp::FILE_NAME)
                        .unwrap()
                        .to_vec()
                });
                let o = stamp::decode(&bytes).unwrap();
                assert_ne!(o.source_volume, st.source_volume);
                assert_eq!(
                    (
                        o.source_generation,
                        o.source_meta_seq,
                        o.source_owner_generation
                    ),
                    (
                        st.source_generation,
                        st.source_meta_seq,
                        st.source_owner_generation
                    )
                );
                assert_eq!(
                    (o.source_clean, o.source_other),
                    (st.source_clean, st.source_other)
                );
            }
            _ => {
                let calls = Arc::new(AtomicU64::new(0));
                let q = p.clone();
                p.with_world(|w| {
                    w.set_lock_probe(Some(Arc::new(move || {
                        // The swap lock, the copy lock, the copy's, the source's.
                        if calls.fetch_add(1, Ordering::SeqCst) == 3 {
                            let d = q.open_dir(Path::new(DIR), false).unwrap();
                            let (x, c) = (
                                FileName::new("x").unwrap(),
                                FileName::new(CONTAINER).unwrap(),
                            );
                            let f = q.create_file(&d, &x).unwrap();
                            q.rename_across(&d, &x, &d, &c, &f).unwrap().unwrap();
                        }
                    })));
                });
            }
        }
        let e = swap(&p, None, false).unwrap_err();
        p.with_world(|w| w.set_lock_probe(None));
        assert!(changed(&e), "case {case}: {e:?}");
        assert!(has(&p, TO, CONTAINER), "case {case}");
        assert!(has(&p, TO, stamp::FILE_NAME), "case {case}");
        if case == 0 {
            assert_ne!(volume_in(&p, TO), st.copy_volume);
        } else {
            assert_eq!(volume_in(&p, TO), st.copy_volume, "case {case}");
        }
    }
}

/// One directory given as both (two spellings of one: the native tests):
/// refused before anything is touched (its own container would otherwise pass as the
/// one file under both names, and be unlinked).
#[test]
fn test_one_directory_given_twice_is_refused() {
    let p = SimPlatform::new(SimConfig::volatile(8280));
    drop(source(&p));
    copy(&p);
    let e = swap_into(
        p.clone(),
        Path::new(TO),
        Path::new(TO),
        SwapOptions::default(),
    )
    .unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::InvalidOptions,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(has(&p, TO, CONTAINER) && has(&p, TO, stamp::FILE_NAME));
}

/// A directory sync after the rename failing: the source's or the copy's
/// first is `DurabilityUnknown` (whether the swap is durable is not
/// known), the last (after the stamp's removal) `Io`; run again, each
/// swap finishes or has finished, and the store is the copy.
#[test]
fn test_a_failed_sync_after_the_rename() {
    for (n, unknown) in [(1u64, true), (2, true), (3, false)] {
        let p = SimPlatform::new(SimConfig::volatile(8290 + n));
        drop(source(&p));
        copy(&p);
        let st = stamp_in(&p);
        p.with_world(|w| w.faults_mut().fail_dir_sync = Some(w.dir_syncs() + n));
        let e = swap(&p, None, false).unwrap_err();
        p.with_world(|w| w.faults_mut().fail_dir_sync = None);
        assert_eq!(
            matches!(e, Error::DurabilityUnknown { .. }),
            unknown,
            "sync {n}: {e:?}"
        );
        assert_eq!(matches!(e, Error::Io { .. }), !unknown, "sync {n}: {e:?}");
        match swap(&p, None, false) {
            Ok(r) => assert!(r.resumed, "sync {n}"),
            // The stamp's removal applied, its sync failed: the swap made.
            Err(Error::NotWritten {
                cause: NotWrittenCause::NoStamp,
                ..
            }) => assert!(!unknown, "sync {n}"),
            Err(e) => panic!("sync {n}: {e:?}"),
        }
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        if has(&p, TO, stamp::FILE_NAME) {
            swap(&p, None, false).unwrap();
        }
        assert_swapped(&p, st.copy_volume);
    }
}

/// Whether a refused rename changed nothing is asked of the folder renamed
/// into, the source's: the copy's may be where another file system answers.
#[test]
fn test_a_refused_swap_asks_about_the_sources_folder() {
    let held = OsError {
        code: 32,
        source: OsErrorSource::Win32,
    };
    for (dir, known) in [(DIR, true), (TO, false)] {
        let p = SimPlatform::new(SimConfig::volatile(8296));
        drop(source(&p));
        copy(&p);
        p.with_world(|w| {
            w.set_refusals_known_in(Path::new(dir));
            w.set_refuse_name(Some((CONTAINER, held)));
        });
        let e = swap(&p, None, false).unwrap_err();
        assert_eq!(
            matches!(
                e,
                Error::NotWritten {
                    cause: NotWrittenCause::NameBusy,
                    ..
                }
            ),
            known,
            "{dir}: {e:?}"
        );
        assert_eq!(
            matches!(e, Error::DurabilityUnknown { .. }),
            !known,
            "{dir}"
        );
    }
}

/// The rename refused at a held source: busy only where that is known to
/// come before any change, else unknown. Run again, the swap is made.
#[test]
fn test_a_held_source_is_busy_only_where_that_is_known() {
    let held = OsError {
        code: 32,
        source: OsErrorSource::Win32,
    };
    for known in [true, false] {
        let p = SimPlatform::new(SimConfig::volatile(8295));
        drop(source(&p));
        copy(&p);
        let st = stamp_in(&p);
        p.with_world(|w| {
            w.set_refusals_known(known);
            w.set_refuse_name(Some((CONTAINER, held)));
        });
        let e = swap(&p, None, false).unwrap_err();
        p.with_world(|w| w.set_refuse_name(None));
        assert!(has(&p, TO, CONTAINER) && has(&p, TO, stamp::FILE_NAME));
        match e {
            Error::NotWritten {
                cause: NotWrittenCause::NameBusy,
                ..
            } => assert!(known),
            Error::DurabilityUnknown { op: Op::Rename, .. } => assert!(!known),
            e => panic!("{known}: {e:?}"),
        }
        assert!(!swap(&p, None, false).unwrap().resumed);
        assert_swapped(&p, st.copy_volume);
    }
}
