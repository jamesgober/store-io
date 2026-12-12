//! The source stamp a copy leaves beside itself (`store.sio.source`, R5.7,
//! V8b; `docs/FORMAT.md` Part IV), on the simulator: what it records of
//! both stores' volume records (read here from the media, not through the
//! engine), the source's other volume slot in each state, a format-1
//! source, and the leftovers a crashed copy or an unfinished swap leaves.

#![allow(clippy::unwrap_used, clippy::expect_used, unused_results, missing_docs)]

mod format2_util;

use std::path::{Path, PathBuf};

use format2_util::*;
use store_io_core::error::{Error, Named, NotWrittenCause};
use store_io_engine::{CONTAINER, COPYING, CopyOptions, Store, copy_store};
use store_io_format::slot::{Expect, FORMAT_1, FORMAT_2, SlotIndex, SlotStatus, validate};
use store_io_format::stamp::{self, Losses, OtherSlot, SourceStamp};
use store_io_platform::{FileMode, FileName, Platform};
use store_io_sim::{CrashMode, SimConfig, SimPlatform};

const B: u64 = 4096;
/// The copy's directory (the source is in `DIR`).
const TO: &str = "/copy";

fn copy(p: &SimPlatform) -> Result<store_io_engine::CopyReport, Error> {
    copy_store(
        p.clone(),
        Path::new(DIR),
        Path::new(TO),
        CopyOptions {
            store: opts(),
            ..CopyOptions::default()
        },
    )
}

/// The stamp in `dir`, decoded.
fn stamp_in(p: &SimPlatform, dir: &str) -> SourceStamp {
    let bytes = p.with_world(|w| {
        w.media_of(&PathBuf::from(dir), stamp::FILE_NAME)
            .expect("a stamp")
            .to_vec()
    });
    stamp::decode(&bytes).unwrap()
}

/// One volume slot as the media holds it: its status, and for a valid one
/// its header's volume id and `meta_seq`, and its payload's owner
/// generation.
struct Slot {
    status: SlotStatus,
    volume: [u8; 16],
    meta_seq: u64,
    owner: u64,
}

/// The volume record's two slots in `dir`'s container (offsets 0 and `B`).
fn volume_slots(p: &SimPlatform, dir: &str, format: u16) -> [Slot; 2] {
    volume_slots_of(p, dir, CONTAINER, format)
}

/// The same of the container named `name`.
fn volume_slots_of(p: &SimPlatform, dir: &str, name: &str, format: u16) -> [Slot; 2] {
    let media = p.with_world(|w| w.media_of(&PathBuf::from(dir), name).unwrap().to_vec());
    let at = |i: usize| &media[i * B as usize..(i + 1) * B as usize];
    // The volume id from whichever slot carries a header.
    let volume: [u8; 16] = [0, 1]
        .into_iter()
        .map(|i| at(i)[32..48].try_into().unwrap())
        .find(|v: &[u8; 16]| *v != [0; 16])
        .unwrap();
    [0usize, 1].map(|i| {
        let s = at(i);
        let status = validate(
            s,
            &Expect {
                volume_uuid: volume,
                object_id: 0,
                slot_offset: i as u64 * B,
                slot_index: if i == 0 { SlotIndex::A } else { SlotIndex::B },
                log2_slot_size: 12,
                format_major: format,
                numbered: format == FORMAT_2,
            },
        );
        Slot {
            status,
            volume,
            meta_seq: u64::from_le_bytes(s[96..104].try_into().unwrap()),
            owner: u64::from_le_bytes(s[136..144].try_into().unwrap()),
        }
    })
}

fn generation(s: &Slot) -> Option<u64> {
    match s.status {
        SlotStatus::Valid(info) => Some(info.generation),
        _ => None,
    }
}

/// The winning slot (the higher valid generation) and the other.
fn winner(slots: &[Slot; 2]) -> (&Slot, &Slot) {
    match (generation(&slots[0]), generation(&slots[1])) {
        (Some(a), Some(b)) if b > a => (&slots[1], &slots[0]),
        (Some(_), _) => (&slots[0], &slots[1]),
        _ => (&slots[1], &slots[0]),
    }
}

/// A source store in `DIR`: a page region with a page written, a slot
/// with an object.
fn source(p: &SimPlatform) -> Store<SimPlatform> {
    let s = create(p);
    let pages = s.provision_page_region("pages", 8 * B).unwrap();
    let _receipt = pages
        .write_durable(pages.pos(B).unwrap(), &[0xAB; B as usize])
        .unwrap();
    drop(pages);
    let _receipt = s.provision_slot("manifest").unwrap().commit(b"m").unwrap();
    s
}

/// The source's file identity, as the platform gives it.
fn identity(p: &SimPlatform, dir: &str) -> (u64, u128) {
    let d = p.open_dir(Path::new(dir), false).unwrap();
    let f = p
        .open_file(&d, &FileName::new(CONTAINER).unwrap(), FileMode::ReadOnly)
        .unwrap();
    let id = p.file_identity(&f).unwrap();
    (id.volume, id.file)
}

/// A copy of a closed store: the stamp holds the source's file identity,
/// volume id and volume record (both slots valid, clean), the copy's volume
/// id and both its slots' generations as its clean close left them, and
/// no losses; the copy opens closed cleanly.
#[test]
fn test_a_copy_stamps_both_stores_volume_records() {
    let p = SimPlatform::new(SimConfig::volatile(8101));
    drop(source(&p));
    copy(&p).unwrap();
    let st = stamp_in(&p, TO);
    let src = volume_slots(&p, DIR, FORMAT_2);
    let (win, other) = winner(&src);
    assert_eq!(st.source_volume, win.volume);
    assert_eq!(Some(st.source_generation), generation(win));
    assert_eq!(
        st.source_other,
        OtherSlot::Valid {
            generation: generation(other).unwrap()
        }
    );
    assert_eq!(st.source_meta_seq, win.meta_seq);
    assert!(st.source_meta_seq > 0);
    assert_eq!(st.source_owner_generation, win.owner);
    assert!(st.source_clean);
    assert_eq!(
        (st.source_file_volume, st.source_file_id),
        identity(&p, DIR)
    );
    let dst = volume_slots(&p, TO, FORMAT_2);
    let (win, other) = winner(&dst);
    assert_eq!(st.copy_volume, win.volume);
    assert_ne!(st.copy_volume, st.source_volume);
    assert_eq!(Some(st.copy_generation), generation(win));
    assert_eq!(Some(st.copy_other_generation), generation(other));
    assert_eq!(st.copy_owner_generation, win.owner);
    assert_eq!(st.losses, Losses::default());
    let s = Store::open_readonly(p.clone(), Path::new(TO), opts()).unwrap();
    assert!(s.report().metadata.clean_close);
}

/// The source's other volume slot in each state: never written (a store
/// that crashed before its first close: slot B blank opposite generation
/// 1), valid, damaged (torn by hand), and blank opposite a winner past
/// generation 1 (damage, as the format's judgement has it).
#[test]
fn test_the_source_other_slot_in_each_state() {
    // Never written: the source not closed cleanly.
    let p = SimPlatform::new(SimConfig::volatile(8102));
    crash_open(&p, source(&p));
    copy(&p).unwrap();
    let st = stamp_in(&p, TO);
    assert_eq!(st.source_other, OtherSlot::Blank);
    assert_eq!(st.source_generation, 1);
    assert!(!st.source_clean);

    // Damaged: the older slot's payload torn, or zeroed (blank opposite a
    // winner past generation 1); the winner in slot B (closed), or in slot A
    // (opened again and not closed).
    let cases = [
        (8103u64, false, false),
        (8104, true, false),
        (8109, false, true),
        (8110, true, true),
    ];
    for (seed, zeroed, reopened) in cases {
        let p = SimPlatform::new(SimConfig::volatile(seed));
        drop(source(&p));
        if reopened {
            crash_open(&p, open(&p));
        }
        let src = volume_slots(&p, DIR, FORMAT_2);
        let (win, _) = winner(&src);
        let g = generation(win).unwrap();
        assert!(g > 1);
        let older = if std::ptr::eq(win, &src[0]) { B } else { 0 };
        assert_eq!(older == B, reopened, "the winner's slot");
        if zeroed {
            put(&p, older, &[0; B as usize]);
        } else {
            let mut block = media_in(&p, DIR)[older as usize..(older + B) as usize].to_vec();
            // Inside the payload (bytes 128 to 192): its CRC fails.
            block[150..160].fill(0x5A);
            put(&p, older, &block);
        }
        let src = volume_slots(&p, DIR, FORMAT_2);
        let (_, other) = winner(&src);
        // Blank when zeroed, else neither blank nor valid.
        let blank = matches!(other.status, SlotStatus::Blank);
        assert_eq!(blank, zeroed, "{:?}", other.status);
        assert!(generation(other).is_none(), "{:?}", other.status);
        copy(&p).unwrap();
        let st = stamp_in(&p, TO);
        let what = format!("zeroed: {zeroed}, reopened: {reopened}");
        assert_eq!(st.source_other, OtherSlot::Damaged, "{what}");
        assert_eq!(st.source_generation, g);
    }
}

/// A blank slot A opposite a winner of generation 1 in slot B (crafted:
/// no history of store-io's leaves it) is damage, not a slot never written:
/// only slot B blank opposite generation 1 is (`docs/FORMAT.md` section
/// 14).
#[test]
fn test_slot_a_blank_opposite_generation_1_is_damage() {
    let p = SimPlatform::new(SimConfig::volatile(8108));
    crash_open(&p, source(&p));
    let vb = volume_copy_b(&p, 1, false);
    put(&p, B, &vb);
    put(&p, 0, &[0; B as usize]);
    let src = volume_slots(&p, DIR, FORMAT_2);
    assert!(matches!(src[0].status, SlotStatus::Blank));
    assert_eq!(generation(&src[1]), Some(1));
    copy(&p).unwrap();
    let st = stamp_in(&p, TO);
    assert_eq!(st.source_other, OtherSlot::Damaged);
    assert_eq!(st.source_generation, 1);
}

/// A format-1 source: `meta_seq` 0, never clean (format 1 records no clean
/// close), its volume record's slots as read.
#[test]
fn test_a_format_1_source_is_stamped() {
    let p = SimPlatform::new(SimConfig::volatile(8105));
    let s = Store::create(
        p.clone(),
        Path::new(DIR),
        store_io_engine::StoreOptions {
            container_format: FORMAT_1,
            ..opts()
        },
    )
    .unwrap();
    let _receipt = s.provision_slot("manifest").unwrap().commit(b"m").unwrap();
    drop(s);
    copy(&p).unwrap();
    let st = stamp_in(&p, TO);
    let src = volume_slots(&p, DIR, FORMAT_1);
    let (win, _) = winner(&src);
    assert_eq!(st.source_meta_seq, 0);
    assert!(!st.source_clean);
    assert_eq!(Some(st.source_generation), generation(win));
    assert_eq!(st.source_volume, win.volume);
}

/// What a crashed copy or an unfinished swap leaves in the copy's
/// directory: a stamp beside the temporary store is a crashed copy's, and
/// the next copy removes both and runs; a stamp alone is a swap's (its copy
/// renamed away), and a copy is refused `SwapPending`, the stamp kept; a
/// copy into a directory holding a stamped copy is refused as before.
#[test]
fn test_a_stamp_left_behind() {
    let p = SimPlatform::new(SimConfig::volatile(8106));
    drop(source(&p));
    let d = p.open_dir(Path::new(TO), true).unwrap();
    let put_file = |name: &str| {
        let f = p.create_file(&d, &FileName::new(name).unwrap()).unwrap();
        p.flush_all(&f).unwrap();
        p.sync_dir(&d).unwrap();
    };
    let stamp_bytes = || {
        p.with_world(|w| {
            w.media_of(&PathBuf::from(TO), stamp::FILE_NAME)
                .map(<[u8]>::to_vec)
        })
    };

    // A stamp alone: refused, kept.
    put_file(stamp::FILE_NAME);
    let e = copy(&p).unwrap_err();
    assert!(
        matches!(
            e,
            Error::NotWritten {
                cause: NotWrittenCause::SwapPending,
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(stamp_bytes(), Some(Vec::new()), "the stamp kept");

    // Beside a temporary store: a crashed copy's, removed, the stamp's
    // removal synced before the temporary's (a file system may keep one
    // unlink and lose another: never a stamp alone). Before each step of
    // the copy: the directory syncs so far, whether the stamp is there,
    // and whether the temporary is still the crashed copy's (the copy
    // makes its own under the name).
    put_file(COPYING);
    let old = p.with_world(|w| w.file_id(&PathBuf::from(TO), COPYING));
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    p.with_world(|w| {
        let (p, seen) = (p.clone(), std::sync::Arc::clone(&seen));
        w.set_step_probe(Some(std::sync::Arc::new(move || {
            let at = p.with_world(|w| {
                let has = |n: &str| w.media_of(&PathBuf::from(TO), n).is_some();
                let temp = w.file_id(&PathBuf::from(TO), COPYING);
                (w.dir_syncs(), has(stamp::FILE_NAME), temp == old)
            });
            seen.lock().unwrap().push(at);
            false
        })));
    });
    copy(&p).unwrap();
    p.with_world(|w| w.set_step_probe(None));
    let seen = seen.lock().unwrap();
    // The syncs before the stamp's unlink, and when the copy's own
    // temporary is first seen: at least one sync between.
    let gone = seen.iter().position(|s| !s.1).expect("the stamp removed");
    let before = seen[gone - 1].0;
    let replaced = seen.iter().find(|s| !s.2).expect("the temporary removed").0;
    assert!(
        replaced > before,
        "the stamp's removal not synced before the temporary's: {seen:?}"
    );
    assert_eq!(stamp_bytes().unwrap().len(), stamp::LEN);
    let st = stamp_in(&p, TO);

    // A stamped copy in place: refused, the stamp kept.
    let e = copy(&p).unwrap_err();
    assert!(
        matches!(e, Error::AlreadyExists { what: Named::Store }),
        "{e:?}"
    );
    assert_eq!(stamp_in(&p, TO), st);
}

/// A copy that succeeded, then power lost with everything not flushed: the
/// stamp is there whole (it was flushed and its entry synced before the
/// rename), as the copy left it.
#[test]
fn test_a_stamp_survives_a_power_loss_after_its_copy() {
    let p = SimPlatform::new(SimConfig::volatile(8112));
    drop(source(&p));
    copy(&p).unwrap();
    let before = stamp_in(&p, TO);
    p.with_world(|w| w.crash(&CrashMode::LoseAll));
    assert_eq!(stamp_in(&p, TO), before);
    assert_eq!(
        before.copy_volume,
        winner(&volume_slots(&p, TO, FORMAT_2)).0.volume
    );
}

/// The stamp's write comes back short: the copy fails (what reached the
/// stamp is unknown), nothing is put in place, and the next copy runs.
#[test]
fn test_a_short_stamp_write_fails_the_copy() {
    let writes = |p: &SimPlatform| p.with_world(|w| w.writes());
    let p = SimPlatform::new(SimConfig::volatile(8111));
    drop(source(&p));
    let before = writes(&p);
    copy(&p).unwrap();
    // The stamp's is the copy's last write.
    let last = writes(&p) - before;
    let p = SimPlatform::new(SimConfig::volatile(8111));
    drop(source(&p));
    p.with_world(|w| w.faults_mut().short_write = Some(w.writes() + last));
    let e = copy(&p).unwrap_err();
    p.with_world(|w| w.faults_mut().short_write = None);
    assert!(
        matches!(
            e,
            Error::DurabilityUnknown {
                op: store_io_core::error::Op::Write,
                ..
            }
        ),
        "{e:?}"
    );
    let has = |name: &str| p.with_world(|w| w.media_of(&PathBuf::from(TO), name).is_some());
    assert!(!has(CONTAINER), "nothing in place");
    // The stamp's write, not the clean close's: that close is durable (the
    // temporary store's volume slots both valid).
    let temp = volume_slots_of(&p, TO, COPYING, FORMAT_2);
    assert!(
        temp.iter().all(|s| generation(s).is_some()),
        "the close done"
    );
    copy(&p).unwrap();
    stamp_in(&p, TO);
}

/// A power cut at every write of a copy, the stamp's included: the copy's
/// directory holds no store, or the whole copy with its stamp (never a copy
/// without one); the next copy runs.
#[test]
fn test_a_power_cut_at_any_write_leaves_a_stamped_copy_or_none() {
    let mut k = 1u64;
    loop {
        let p = SimPlatform::new(SimConfig::volatile(8107 + k));
        drop(source(&p));
        p.with_world(|w| w.faults_mut().fail_submit = Some((w.write_submits() + k, 5)));
        let r = copy(&p);
        p.with_world(|w| {
            w.faults_mut().fail_submit = None;
            w.crash(&CrashMode::Random);
        });
        let has = |name: &str| p.with_world(|w| w.media_of(&PathBuf::from(TO), name).is_some());
        if has(CONTAINER) {
            assert!(has(stamp::FILE_NAME), "write {k}: a copy without its stamp");
            let st = stamp_in(&p, TO);
            assert_eq!(
                st.copy_volume,
                winner(&volume_slots(&p, TO, FORMAT_2)).0.volume
            );
        } else {
            copy(&p).unwrap();
            stamp_in(&p, TO);
        }
        if r.is_ok() {
            break;
        }
        k += 1;
        assert!(k < 400, "a copy never finished");
    }
    assert!(k > 5, "{k} writes");
}
