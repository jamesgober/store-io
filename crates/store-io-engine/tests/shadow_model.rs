//! The engine's shadow regions against the shared writer oracle (V10c4,
//! D-203 Q14, plan section 6.4): seeded random lives on the simulator
//! (provisioning, transactions with random writes, commits, aborts,
//! snapshots held across commits, reopens, crashes at random points with
//! random fates of the cached writes, on volatile, power-safe and
//! 512-byte-sector devices, decay of a header slot between opens, accepts
//! of the rollbacks reported, and a release at the end). Every open is
//! held to the oracle's [`Truth`]: no acknowledged commit lost without a
//! rollback naming its version, no version ever naming two states, the
//! cause `UncleanStop` only after an unclean stop; every read to the
//! contents of exactly the version served, its root bytes and log
//! position too; and the open after the slot not used decays to the
//! report section 22's table gives. Crash points come from the steps the
//! same operation was measured to take, so a change to its reads or
//! writes moves them with it; every operation is capped in steps, so a
//! loop fails rather than hangs. Also the 10,000-commit leak test: the
//! free count comes back after every commit once no snapshot holds older
//! pages.
//!
//! `SHADOW_MODEL_LIVES` sets the lives per device (default 20; a value
//! that does not parse panics). Below 20 the run skips its coverage
//! asserts (that each key path was reached), which assume that many.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    unused_results,
    unused_must_use,
    clippy::print_stderr
)]

mod format2_util;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use format2_util::*;
use store_io_core::error::{Error, NotWrittenCause};
use store_io_engine::test_hook::shadow_probe;
use store_io_engine::{CONTAINER, ShadowCause, ShadowLoss, ShadowRegion, ShadowSnapshot, Store};
use store_io_format::crc32c::crc32c;
use store_io_format::shadow::{
    Loss, Rollback, RollbackCause, decode_root, decode_shadow_header, stamp_version,
};
use store_io_format::shadow_oracle::{Rng, Truth};
use store_io_sim::{CrashMode, SimConfig, SimPlatform, World};

const B: u64 = 4096;
const PS: usize = B as usize;
/// The logical pages of the region a life drives: one map page.
const PAGES: u32 = 24;
/// Sessions (opens) a life runs.
const SESSIONS: usize = 12;
/// The steps any one operation may take before the run fails it.
const STEP_CAP: usize = 100_000;
/// The lives below which the coverage asserts are skipped.
const COVERAGE_LIVES: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Device {
    Volatile,
    PowerSafe,
    /// Volatile, writes torn at 512-byte sectors.
    Sectors,
}

impl Device {
    fn config(self, seed: u64) -> SimConfig {
        match self {
            Self::Volatile => SimConfig::volatile(seed),
            Self::PowerSafe => SimConfig::power_safe(seed),
            Self::Sectors => SimConfig {
                logical_block: 512,
                ..SimConfig::volatile(seed)
            },
        }
    }
}

/// The page `x` as the commit making `state` writes it.
fn content(state: u64, x: u32) -> Vec<u8> {
    let mut v = vec![(state as u8).wrapping_mul(31) ^ x as u8; PS];
    v[..4].copy_from_slice(&x.to_le_bytes());
    v[4..12].copy_from_slice(&state.to_le_bytes());
    v
}

/// A region's retired lists: the version each waits for, and its pages.
type Retired = Vec<(u64, Vec<u32>)>;

/// Retired lists with each list's pages in order (the order kept is
/// the order of release, which is not part of the state).
fn sorted(mut lists: Retired) -> Retired {
    for (_, l) in &mut lists {
        l.sort_unstable();
    }
    lists
}

fn cause(e: &Error) -> Option<NotWrittenCause> {
    match e {
        Error::NotWritten { cause, .. } => Some(*cause),
        _ => None,
    }
}

/// The engine's report in the format's terms.
fn rollback_of(r: &ShadowRegion<SimPlatform>) -> Option<Rollback> {
    r.rollback().map(|rb| Rollback {
        loss: match rb.loss {
            ShadowLoss::Lost { version } => Loss::Lost(version),
            ShadowLoss::PossiblyLost { version } => Loss::PossiblyLost(version),
            ShadowLoss::NoneLost => Loss::NoneLost,
            other => panic!("an unknown loss {other:?}"),
        },
        cause: match rb.cause {
            ShadowCause::UncleanStop => RollbackCause::UncleanStop,
            ShadowCause::Decayed => RollbackCause::Decayed,
            other => panic!("an unknown cause {other:?}"),
        },
    })
}

/// How a slot decays between two opens.
#[derive(Debug, Clone, Copy)]
enum Decay {
    /// Its payload CRC fails, its header intact.
    Payload,
    /// Zeroed: reads as never written.
    Zeroed,
    /// Its reads fail (a latent sector error), for one session.
    Unreadable,
    /// Its root's first directory page fails its CRC (the slot whole):
    /// the root decodes, its version known, its tree damaged.
    Tree,
}

/// What a life has seen, over every life.
#[derive(Debug, Default)]
struct Seen {
    commits: u64,
    /// Commits with a log position.
    logged: u64,
    crashes: u64,
    rollbacks: [u64; 3],
    unclean: u64,
    accepts: u64,
    /// Accepts cut after their first write landed.
    accept_cut_after_write: u64,
    pending: u64,
    /// Roots an open found that the writer was never told of: a commit's.
    found_in_flight: u64,
    /// The same, an accept's stamp.
    found_in_flight_accepts: u64,
    decays: u64,
    /// Tree decays under the root used, and under the other slot's root.
    tree_decays_used: u64,
    tree_decays_other: u64,
    /// Opens after the slot not used decayed, held to section 22's table.
    other_slot_opens: u64,
    aborts: u64,
    snapshot_reads: u64,
    /// The most steps a commit and an accept were measured to take, for
    /// the crash points of later ones.
    commit_steps: std::collections::BTreeMap<usize, usize>,
    accept_steps: usize,
}

/// One life of a region: the truth, the contents of each state, and the
/// writer's own record of what it was told.
struct Life {
    p: SimPlatform,
    rng: Rng,
    truth: Truth,
    /// Per state, the state whose commit last wrote each page (0: never).
    writers: BTreeMap<u64, Vec<u64>>,
    roots: BTreeMap<u64, Vec<u8>>,
    /// Per state, the log position its root carries.
    logs: BTreeMap<u64, Option<u64>>,
    next_state: u64,
    long_roots: bool,
    /// The last stop was a clean close.
    clean: bool,
    /// A write the writer was never told the fate of: its version, the
    /// state it names, and whether it was an accept's.
    in_flight: Option<(u64, u64, bool)>,
    /// The slot not used decayed at the last close: the version used then,
    /// and the report the next open must give.
    other_decayed: Option<(u64, Loss)>,
    /// The header slots' offsets.
    slots: [u64; 2],
    file: u32,
    /// The live state's free and retired pages at the last clean close,
    /// for a reopen with nothing changed in between to find again.
    expect: Option<(Vec<u32>, Retired)>,
    log: String,
}

/// How a session ended.
enum End {
    Clean,
    Crashed,
}

impl Life {
    fn new(device: Device, seed: u64) -> (Self, Store<SimPlatform>) {
        let p = SimPlatform::new(device.config(seed));
        let s = create(&p);
        let r = s.provision_shadow_region("sh", PAGES).unwrap();
        let root = r.snapshot().unwrap().root().to_vec();
        let probe = shadow_probe(&s, "sh").unwrap();
        let ext = probe.fixed.0.0;
        let file = p.with_world(|w| w.file_id(&PathBuf::from(DIR), CONTAINER).unwrap());
        drop(r);
        let mut writers = BTreeMap::new();
        writers.insert(0, vec![0; PAGES as usize]);
        let mut roots = BTreeMap::new();
        roots.insert(0, root);
        let mut logs = BTreeMap::new();
        logs.insert(0, None);
        (
            Self {
                p,
                rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
                truth: Truth::new(1, 0),
                writers,
                roots,
                logs,
                next_state: 1,
                long_roots: device == Device::Sectors,
                clean: true,
                in_flight: None,
                other_decayed: None,
                slots: [ext - 2 * B, ext - B],
                file,
                expect: None,
                log: format!("{device:?} seed {seed}:"),
            },
            s,
        )
    }

    fn root_bytes(&self, state: u64) -> Vec<u8> {
        let n = if self.long_roots { 2000 } else { 16 };
        state
            .to_le_bytes()
            .iter()
            .copied()
            .cycle()
            .take(n)
            .collect()
    }

    /// Every page of `snap` equals the contents of `state`.
    fn check_reads(&self, snap: &ShadowSnapshot<SimPlatform>, state: u64, what: &str) {
        let w = &self.writers[&state];
        let mut out = vec![0xEE; PS];
        for x in 0..PAGES {
            snap.read(x, &mut out)
                .unwrap_or_else(|e| panic!("{what} page {x}: {e}: {}", self.log));
            let want = if w[x as usize] == 0 {
                vec![0; PS]
            } else {
                content(w[x as usize], x)
            };
            assert!(
                out == want,
                "{what} page {x} of state {state}: {}",
                self.log
            );
        }
        assert_eq!(snap.root(), &self.roots[&state][..], "{what}: {}", self.log);
        assert_eq!(
            snap.log_position(),
            self.logs[&state],
            "{what}: the log position: {}",
            self.log
        );
    }

    /// Opens the store, holds the open to the truth, and reads everything.
    fn open_and_check(
        &mut self,
        seen: &mut Seen,
    ) -> (Store<SimPlatform>, ShadowRegion<SimPlatform>, u64) {
        let s = open(&self.p);
        assert!(
            s.unavailable_shadow_regions().is_empty(),
            "a correct writer's region unavailable: {:?}: {}",
            s.unavailable_shadow_regions(),
            self.log
        );
        let r = s.shadow_region("sh").unwrap();
        let v = r.version();
        let rb = rollback_of(&r);
        self.log += &format!(" open:v{v}:{rb:?}");
        let state = match self.truth.state_of(v) {
            Some(st) => st,
            None => {
                let (iv, st, accept) = self
                    .in_flight
                    .filter(|&(iv, _, _)| iv == v)
                    .unwrap_or_else(|| panic!("a root of version {v} never written: {}", self.log));
                assert_eq!(iv, v);
                self.truth.acked(v, st, &self.log);
                if accept {
                    seen.found_in_flight_accepts += 1;
                } else {
                    seen.found_in_flight += 1;
                }
                st
            }
        };
        self.truth.check_open(v, state, rb, self.clean, &self.log);
        // The slot not used decayed after a clean close: the root used is
        // served, reported as section 22's table says (`NoneLost` for a
        // slot of a lower generation whose header reads or whose root's
        // tree failed, `PossiblyLost(S.version + 1)` for one blank or
        // unreadable), `Decayed`.
        if let Some((used, loss)) = self.other_decayed.take() {
            assert_eq!(v, used, "the root used: {}", self.log);
            assert_eq!(
                rb,
                Some(Rollback {
                    loss,
                    cause: RollbackCause::Decayed
                }),
                "{}",
                self.log
            );
            seen.other_slot_opens += 1;
        }
        self.in_flight = None;
        if let Some(rb) = rb {
            seen.rollbacks[match rb.loss {
                Loss::Lost(_) => 0,
                Loss::PossiblyLost(_) => 1,
                Loss::NoneLost => 2,
            }] += 1;
            if rb.cause == RollbackCause::UncleanStop {
                seen.unclean += 1;
            }
        }
        let snap = r.snapshot().unwrap();
        assert_eq!(snap.version(), v);
        self.check_reads(&snap, state, "open");
        drop(snap);
        if let Some((free, retired)) = self.expect.take() {
            if rb.is_none() {
                let probe = shadow_probe(&s, "sh").unwrap();
                assert_eq!(probe.free, free, "free pages after a reopen: {}", self.log);
                assert_eq!(
                    sorted(probe.retired),
                    sorted(retired),
                    "retired pages: {}",
                    self.log
                );
            }
        }
        (s, r, state)
    }

    fn power_fails(
        &mut self,
        held: Vec<(ShadowSnapshot<SimPlatform>, u64)>,
        r: ShadowRegion<SimPlatform>,
        s: Store<SimPlatform>,
    ) {
        self.p.with_world(World::cut_power);
        drop(held);
        drop(r);
        drop(s);
        self.p.with_world(|w| {
            w.faults_mut().bad_ranges.clear();
            w.crash(&CrashMode::Random);
        });
        self.clean = false;
        self.expect = None;
        self.log += " crash";
    }

    /// One commit of random pages; one time in `odds` the power is cut
    /// during it, at a point aimed by the steps a commit of as many
    /// distinct pages took. Returns the new state, or `None` when the power
    /// failed.
    fn commit(
        &mut self,
        r: &ShadowRegion<SimPlatform>,
        state: u64,
        odds: u64,
        seen: &mut Seen,
    ) -> Option<u64> {
        let v = r.version();
        let new = self.next_state;
        self.next_state += 1;
        let mut w = self.writers[&state].clone();
        let n = 1 + self.rng.below(4);
        let mut pages = Vec::new();
        for _ in 0..n {
            let x = self.rng.below(u64::from(PAGES)) as u32;
            w[x as usize] = new;
            pages.push(x);
        }
        let distinct = pages
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        // The steps a commit of this many pages took (else the most any
        // took): the tail window then holds this commit's header write.
        let measured = seen
            .commit_steps
            .get(&distinct)
            .or_else(|| seen.commit_steps.values().max())
            .copied()
            .unwrap_or(0);
        let crash_at = self.crash_point(odds, measured);
        let root = self.root_bytes(new);
        let log = (self.rng.below(2) == 0).then(|| self.rng.below(1 << 40));
        self.writers.insert(new, w);
        self.roots.insert(new, root.clone());
        self.logs.insert(new, log);
        self.truth.issue(v + 1);
        self.in_flight = Some((v + 1, new, false));
        self.log += &format!(" commit{}:{pages:?}:{log:?}", v + 1);
        let run = |life: &Life| -> Result<u64, Error> {
            let mut t = r.begin()?;
            for &x in &pages {
                t.write(x, &content(new, x))?;
            }
            let mut out = vec![0; PS];
            t.read(pages[0], &mut out)?;
            assert!(
                out == content(new, pages[0]),
                "read your writes: {}",
                life.log
            );
            let c = match log {
                Some(at) => t.commit_at(&root, at)?,
                None => t.commit(&root)?,
            };
            Ok(c.version)
        };
        let (out, steps) = probed(&self.p, crash_at, || run(self));
        if crash_at.is_some() && out.is_err() {
            return None;
        }
        let c = out.unwrap_or_else(|e| panic!("commit: {e}: {}", self.log));
        if crash_at.is_none() {
            let most = seen.commit_steps.entry(distinct).or_insert(0);
            *most = (*most).max(steps);
        }
        if log.is_some() {
            seen.logged += 1;
        }
        assert_eq!(c, v + 1, "{}", self.log);
        self.truth.acked(c, new, &self.log);
        self.in_flight = None;
        seen.commits += 1;
        // A crash scheduled past the commit's end: the power fails next.
        if crash_at.is_some() {
            return None;
        }
        Some(new)
    }

    /// Accepts the rollback `r` reports; `crash_at` cuts the power during
    /// it. Returns false when the power failed.
    fn accept(
        &mut self,
        r: &ShadowRegion<SimPlatform>,
        state: u64,
        crash_at: Option<usize>,
        seen: &mut Seen,
    ) -> bool {
        let v = r.version();
        let loss = rollback_of(r).unwrap().loss;
        let stamp = stamp_version(v, loss).unwrap();
        self.truth.issue(stamp);
        self.in_flight = Some((stamp, state, true));
        self.log += &format!(" accept{stamp}");
        let before = self.slot_bytes();
        let (out, steps) = probed(&self.p, crash_at, || r.accept_rollback());
        if crash_at.is_none() {
            seen.accept_steps = seen.accept_steps.max(steps);
        }
        // The power cut fired during the accept and a header slot had
        // changed by then: the cut fell after write 1 reached the device,
        // whatever the call returned. (On a power-safe device a cut before
        // write 2 refuses it before submission, and the accept returns
        // `Ok(stamp)`: write 1 alone is the accept.)
        let fired = crash_at.is_some_and(|k| steps >= k);
        if fired && self.slot_bytes() != before {
            seen.accept_cut_after_write += 1;
        }
        match out {
            Ok(got) => {
                assert_eq!(got, stamp, "{}", self.log);
                self.truth.acked(stamp, state, &self.log);
                self.in_flight = None;
                assert_eq!(r.version(), stamp);
                assert!(r.rollback().is_none());
                seen.accepts += 1;
                crash_at.is_none()
            }
            Err(e) => {
                assert!(crash_at.is_some(), "accept: {e}: {}", self.log);
                false
            }
        }
    }

    /// One session: open, check, accept or leave a rollback, a few
    /// operations, then a clean close or a crash.
    fn session(&mut self, seen: &mut Seen) -> End {
        let (s, r, mut state) = self.open_and_check(seen);
        let mut held: Vec<(ShadowSnapshot<SimPlatform>, u64)> = Vec::new();
        if r.rollback().is_some() {
            if self.rng.below(5) == 0 {
                seen.pending += 1;
                self.log += " pending";
                let refused = match r.begin() {
                    Err(e) => cause(&e),
                    Ok(mut t) => {
                        t.write(0, &content(9999, 0)).unwrap();
                        t.commit(b"x").err().and_then(|e| cause(&e))
                    }
                };
                assert_eq!(
                    refused,
                    Some(NotWrittenCause::RollbackPending),
                    "{}",
                    self.log
                );
            } else {
                let crash = self.crash_point(2, seen.accept_steps);
                if !self.accept(&r, state, crash, seen) {
                    seen.crashes += 1;
                    self.power_fails(held, r, s);
                    return End::Crashed;
                }
            }
        }
        let pending = r.rollback().is_some();
        for _ in 0..1 + self.rng.below(6) {
            match self.rng.below(8) {
                0..=3 if !pending => {
                    // Every point of the steps a commit of as many pages
                    // took, and past the end.
                    match self.commit(&r, state, 3, seen) {
                        Some(new) => state = new,
                        None => {
                            seen.crashes += 1;
                            self.power_fails(held, r, s);
                            return End::Crashed;
                        }
                    }
                }
                4 => held.push((r.snapshot().unwrap(), state)),
                5 => {
                    for (snap, st) in &held {
                        self.check_reads(snap, *st, "a held snapshot");
                        seen.snapshot_reads += 1;
                    }
                    if !held.is_empty() {
                        let i = self.rng.below(held.len() as u64) as usize;
                        held.swap_remove(i);
                    }
                }
                6 if !pending => {
                    let free = r.free_pages();
                    let mut t = r.begin().unwrap();
                    t.write(self.rng.below(u64::from(PAGES)) as u32, &content(9998, 1))
                        .unwrap();
                    drop(t);
                    assert_eq!(
                        r.free_pages(),
                        free,
                        "an abort gives its pages back: {}",
                        self.log
                    );
                    seen.aborts += 1;
                }
                _ => {}
            }
        }
        for (snap, st) in &held {
            self.check_reads(snap, *st, "a held snapshot");
        }
        if self.rng.below(4) == 0 {
            seen.crashes += 1;
            self.power_fails(held, r, s);
            return End::Crashed;
        }
        drop(held);
        let pending = r.rollback().is_some();
        let probe = shadow_probe(&s, "sh").unwrap();
        let (used, used_v) = (usize::from(probe.used_b), r.version());
        if !pending {
            self.expect = Some((probe.free, probe.retired));
        }
        drop(r);
        drop(s);
        self.p.with_world(|w| w.faults_mut().bad_ranges.clear());
        self.clean = true;
        self.log += " close";
        // Decay between opens, once nothing else is damaged.
        if !pending && self.rng.below(3) == 0 {
            let i = self.rng.below(2) as usize;
            let at = self.slots[i];
            let decay = match self.rng.below(4) {
                0 => Decay::Payload,
                1 => Decay::Zeroed,
                2 => Decay::Unreadable,
                _ => Decay::Tree,
            };
            // A tree decays only where the other root's tree is whole and
            // apart (an accept's two roots share theirs).
            let tree = match (self.dir_page(i), self.dir_page(1 - i)) {
                (Some(d), Some(o)) if d != o => Some(d),
                _ => None,
            };
            match decay {
                Decay::Tree => match tree {
                    Some(d) => {
                        let at = self.slots[1] + B + u64::from(d) * B;
                        let mut page = media(&self.p)[at as usize..at as usize + PS].to_vec();
                        page[64] ^= 0xff;
                        put(&self.p, at, &page);
                        if i == used {
                            seen.tree_decays_used += 1;
                        } else {
                            seen.tree_decays_other += 1;
                        }
                    }
                    None => return End::Clean,
                },
                Decay::Payload => tear(&self.p, at),
                Decay::Zeroed => put(&self.p, at, &[0u8; PS]),
                Decay::Unreadable => {
                    let file = self.file;
                    self.p
                        .with_world(|w| w.faults_mut().bad_ranges = vec![(file, at, at + B)]);
                }
            }
            seen.decays += 1;
            self.expect = None;
            if i != used {
                let loss = match decay {
                    Decay::Payload | Decay::Tree => Loss::NoneLost,
                    Decay::Zeroed | Decay::Unreadable => Loss::PossiblyLost(used_v + 1),
                };
                self.other_decayed = Some((used_v, loss));
            }
            self.log += &format!(" decay{i}:{decay:?}");
        }
        End::Clean
    }

    /// Both header slots' bytes as reads see them now (written, durable
    /// or not).
    fn slot_bytes(&self) -> Vec<u8> {
        let [a, b] = self.slots.map(|at| at as usize);
        self.p.with_world(|w| {
            let m = w.visible(self.file).unwrap();
            [&m[a..a + PS], &m[b..b + PS]].concat()
        })
    }

    /// A crash point, one time in `odds`: a step of the `steps` the
    /// operation was measured to take, or one past them (it ends first);
    /// half the time one of its last `TAIL` steps or past them, where its
    /// header writes are (the reads before them may be many); none before
    /// a measurement.
    fn crash_point(&mut self, odds: u64, steps: usize) -> Option<usize> {
        /// The steps from the end that hold an operation's header writes
        /// and their flushes.
        const TAIL: usize = 6;
        if steps == 0 || self.rng.below(odds) != 0 {
            return None;
        }
        let from = match self.rng.below(2) {
            0 => steps.saturating_sub(TAIL),
            _ => 0,
        };
        Some(from + 1 + self.rng.below((steps - from) as u64 + 1) as usize)
    }

    /// The physical page of the first directory page slot `i`'s root
    /// names: `None` unless the slot is whole (its payload CRC good), its
    /// root decodes and that page is written.
    fn dir_page(&self, i: usize) -> Option<u32> {
        let m = media(&self.p);
        let at = self.slots[i] as usize;
        let slot = &m[at..at + PS];
        if slot[..8] != *b"SIOSLOT\0" {
            return None;
        }
        let len = u32::from_le_bytes(slot[72..76].try_into().unwrap()) as usize;
        let payload = slot.get(128..128 + len)?;
        if crc32c(payload).to_le_bytes() != slot[28..32] {
            return None;
        }
        let h = decode_shadow_header(payload, 12).ok()?;
        let root = decode_root(h.root, 12, h.extent.1).ok()?;
        let d = root.dir(0)?;
        d.written().then_some(d.physical)
    }

    /// The release that ends a life: the region gone for good.
    fn release(&mut self, seen: &mut Seen) {
        let (s, r, _) = self.open_and_check(seen);
        let busy = r.snapshot().unwrap();
        let r2 = s.shadow_region("sh").unwrap();
        assert!(
            r2.release().is_err(),
            "a release while a snapshot lives: {}",
            self.log
        );
        drop(busy);
        r.release()
            .unwrap_or_else(|e| panic!("release: {e}: {}", self.log));
        assert!(s.shadow_region("sh").is_err());
        drop(s);
        self.p.with_world(|w| w.faults_mut().bad_ranges.clear());
        let s = open(&self.p);
        assert!(s.shadow_region("sh").is_err(), "{}", self.log);
        assert!(s.shadow_regions().is_empty() && s.unavailable_shadow_regions().is_empty());
    }
}

/// Runs `op`, counting the steps it makes, with the power cut before the
/// `k`-th (if it makes that many): every later step fails, as on a dead
/// device. Past `STEP_CAP` steps the power is cut too, and the run fails:
/// a loop, not a hang.
fn probed<T>(p: &SimPlatform, k: Option<usize>, op: impl FnOnce() -> T) -> (T, usize) {
    let count = Arc::new(AtomicUsize::new(0));
    let c = Arc::clone(&count);
    p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            let n = c.fetch_add(1, Ordering::Relaxed) + 1;
            Some(n) == k || n > STEP_CAP
        })));
    });
    let out = op();
    p.with_world(|w| w.set_step_probe(None));
    let steps = count.load(Ordering::Relaxed);
    assert!(steps <= STEP_CAP, "an operation ran past {STEP_CAP} steps");
    (out, steps)
}

fn lives() -> u64 {
    match std::env::var("SHADOW_MODEL_LIVES") {
        Ok(v) => v
            .parse()
            .unwrap_or_else(|_| panic!("SHADOW_MODEL_LIVES={v:?} is not a number")),
        Err(_) => 20,
    }
}

/// The lives on `device`, and whether there were enough of them for the
/// coverage asserts.
fn run(device: Device, base: u64) -> (Seen, bool) {
    let mut seen = Seen::default();
    let n = lives();
    for i in 0..n {
        let seed = base + i;
        let (mut life, s) = Life::new(device, seed);
        drop(s);
        for _ in 0..SESSIONS {
            let _ = life.session(&mut seen);
        }
        life.release(&mut seen);
    }
    eprintln!("shadow model ({device:?}): {seen:?}");
    let covered = n >= COVERAGE_LIVES;
    if covered {
        assert!(
            seen.commits > 0
                && seen.logged > 0
                && seen.crashes > 0
                && seen.decays > 0
                && seen.tree_decays_used > 0
                && seen.tree_decays_other > 0
                && seen.other_slot_opens > 0
                && seen.accepts > 0,
            "{seen:?}"
        );
    }
    (seen, covered)
}

/// Random lives on a volatile device: roots in flight found by the next
/// open. (Its 4 KiB slot writes never tear, so `UncleanStop`, which needs
/// a torn slot whose old header reads, is the sector device's.)
#[test]
fn test_model_volatile() {
    let (seen, covered) = run(Device::Volatile, 3100);
    if covered {
        assert!(
            seen.rollbacks.iter().sum::<u64>() > 0
                && seen.found_in_flight > 0
                && seen.accept_cut_after_write > 0,
            "{seen:?}"
        );
    }
}

/// Random lives on a power-safe device: no flushes, each write durable
/// when it completes. A cut after an accept's first write refuses the
/// second before submission (`Interrupted`), and the accept still
/// succeeds (write 1 alone is the accept); the next open serves the
/// stamped twin. (No root is found in flight here: a header write is
/// the last step of a commit, so a cut lands before it, leaving the old
/// root, or after the call has its answer.)
#[test]
fn test_model_power_safe() {
    let (seen, covered) = run(Device::PowerSafe, 3200);
    if covered {
        assert!(seen.accept_cut_after_write > 0, "{seen:?}");
    }
}

/// Random lives on a device that tears writes at 512-byte sectors: a
/// root torn in flight is reported, `UncleanStop`.
#[test]
fn test_model_sectors() {
    let (seen, covered) = run(Device::Sectors, 3300);
    if covered {
        assert!(
            seen.found_in_flight > 0 && seen.unclean > 0 && seen.accept_cut_after_write > 0,
            "{seen:?}"
        );
    }
}

/// 10,000 commits, each rewriting one page, with snapshots opened and
/// dropped along the way: once no snapshot holds older pages, the free
/// count is the same after every commit (nothing leaks), and a reopen
/// finds the live state's free and retired pages exactly.
#[test]
fn test_ten_thousand_commits_leak_nothing() {
    let p = SimPlatform::new(SimConfig::volatile(3400));
    let s = create(&p);
    let r = s.provision_shadow_region("sh", 40).unwrap();
    let n = r.physical();
    let mut held: Vec<ShadowSnapshot<SimPlatform>> = Vec::new();
    let mut held_since = 0u32;
    let mut steady = None;
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for i in 0..10_000u32 {
        let x = i % 40;
        let mut t = r.begin().unwrap();
        t.write(x, &content(u64::from(i) + 1, x)).unwrap();
        assert_eq!(t.commit(b"").unwrap().version, u64::from(i) + 2);
        if rng.below(50) == 0 {
            if held.is_empty() {
                held_since = i;
            }
            held.push(r.snapshot().unwrap());
        }
        // Held at most ten commits: each holds three more pages back, and
        // the default reserve is 80.
        if !held.is_empty() && (rng.below(5) == 0 || i - held_since >= 10) {
            held.clear();
        }
        if held.is_empty() && i >= 40 {
            // Every page written: the root reaches 40 data pages, one map
            // page and one directory page; the older root's three
            // replaced pages wait for the next commit.
            let want = n - 42 - 3;
            assert_eq!(r.free_pages(), want, "commit {i}");
            steady = Some(want);
        }
    }
    held.clear();
    assert!(steady.is_some());
    let mut out = vec![0; PS];
    let snap = r.snapshot().unwrap();
    for x in 0..40u32 {
        snap.read(x, &mut out).unwrap();
        let last = (9_960..10_000).find(|i| i % 40 == x).unwrap();
        assert!(out == content(u64::from(last) + 1, x), "page {x}");
    }
    drop(snap);
    let live = shadow_probe(&s, "sh").unwrap();
    drop(r);
    drop(s);
    let s = open(&p);
    let again = shadow_probe(&s, "sh").unwrap();
    assert_eq!(
        (again.free, sorted(again.retired)),
        (live.free, sorted(live.retired))
    );
}
