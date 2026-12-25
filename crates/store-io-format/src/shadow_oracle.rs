//! The reference model of a correct shadow-region writer, shared by the
//! format's judge test and the engine's model test (D-203 Q14), so the
//! two cannot drift apart. Not an API: compiled for this crate's tests
//! and, for other crates' tests, behind the non-default `__test-oracle`
//! feature (unstable, for this workspace's tests only); it panics on any broken rule, as a test should.
//!
//! Two levels:
//! - [`Held`], [`Cond`], [`Sim`], [`write_slot`] and [`check_verdict`]
//!   model each header slot's true contents and how it reads back, and
//!   check the judge's verdict against them (the format's simulation).
//! - [`Truth`] keeps what a writer was told: the versions acknowledged and
//!   the state each names. [`Truth::check_open`] holds every open, the
//!   format's simulated ones and the engine's real ones alike, to the
//!   rules of `docs/FORMAT.md` section 22 that a caller can see.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test oracle: a broken rule is a panic"
)]

use std::collections::BTreeMap;

use crate::shadow::{Loss, NoRoot, Rollback, RollbackCause, RootSlot, RootVerdict};

/// What a slot truly holds: the root last written to it.
#[derive(Debug, Clone, Copy)]
pub struct Held {
    /// The root's version.
    pub version: u64,
    /// The slot's generation.
    pub generation: u64,
    /// The open that wrote it.
    pub owner: u64,
    /// The root is flagged a twin.
    pub twin: bool,
    /// The state the root names (twins name one state).
    pub state: u64,
    /// The write completed durably (a commit acknowledged).
    pub acked: bool,
}

/// How a slot reads back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    /// As written.
    Ok,
    /// Its payload CRC fails, its own header readable.
    Payload,
    /// Torn: the old header (this generation and owner) over new payload
    /// bytes.
    Stale(u64, u64),
    /// Its reads fail.
    Unreadable,
    /// Zeroed (a trim or an unmapped sector): reads as never written.
    Zeroed,
    /// A page only its root reaches fails its CRC.
    Tree,
}

/// One header slot: what it holds and how it reads.
#[derive(Debug, Clone, Copy)]
pub struct Sim {
    /// The root last written, if any.
    pub held: Option<Held>,
    /// How it reads back.
    pub cond: Cond,
}

impl Sim {
    /// The slot as the judge is shown it.
    #[must_use]
    pub fn shown(&self) -> RootSlot {
        let Some(h) = self.held else {
            return RootSlot::Blank;
        };
        match self.cond {
            Cond::Ok => RootSlot::Usable {
                version: h.version,
                generation: h.generation,
                twin: h.twin,
            },
            Cond::Payload => RootSlot::Damaged {
                generation: h.generation,
                owner: h.owner,
                version: None,
            },
            Cond::Stale(generation, owner) => RootSlot::Damaged {
                generation,
                owner,
                version: None,
            },
            Cond::Unreadable => RootSlot::Unreadable,
            Cond::Zeroed => RootSlot::Blank,
            Cond::Tree => RootSlot::Damaged {
                generation: h.generation,
                owner: h.owner,
                version: Some(h.version),
            },
        }
    }

    /// The generation and owner its header shows, if readable.
    #[must_use]
    pub fn header(&self) -> Option<(u64, u64)> {
        let h = self.held?;
        match self.cond {
            Cond::Ok | Cond::Payload | Cond::Tree => Some((h.generation, h.owner)),
            Cond::Stale(g, o) => Some((g, o)),
            Cond::Unreadable | Cond::Zeroed => None,
        }
    }
}

/// A small seeded generator (xorshift64), the same sequence everywhere.
#[derive(Debug, Clone)]
pub struct Rng(pub u64);

impl Rng {
    /// A number in `[0, n)`; `n` must be at least 1.
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// One header write by open `h.owner`: durable, or a crash leaving the
/// slot as it was or torn three ways. Returns whether it completed.
pub fn write_slot(rng: &mut Rng, slot: &mut Sim, mut h: Held, crash: bool) -> bool {
    let before = *slot;
    let outcome = if crash { 1 + rng.below(4) } else { 0 };
    if outcome == 1 {
        return false;
    }
    h.acked = outcome == 0;
    slot.held = Some(h);
    slot.cond = match outcome {
        0 => Cond::Ok,
        2 => Cond::Payload,
        3 => before
            .header()
            .map_or(Cond::Unreadable, |(g, o)| Cond::Stale(g, o)),
        _ => Cond::Unreadable,
    };
    outcome == 0
}

/// Checks a verdict against what the slots truly hold.
pub fn check_verdict(slots: &[Sim; 2], last: Option<u64>, verdict: RootVerdict, log: &str) {
    // The writer's invariant: a twin's partner generation holds its
    // state, whatever was written since.
    for i in 0..2 {
        if let (Some(t), Some(o)) = (slots[i].held, slots[1 - i].held) {
            if t.twin && o.generation == t.generation + 1 {
                assert_eq!(
                    (o.state, o.version),
                    (t.state, t.version),
                    "a twin's partner generation reused: {log}"
                );
            }
            if t.version == o.version {
                assert_eq!(t.state, o.state, "one version, two states: {log}");
            }
        }
    }
    let shown = [slots[0].shown(), slots[1].shown()];
    let usable = |s: RootSlot| matches!(s, RootSlot::Usable { .. });
    let (side, rollback) = match verdict {
        RootVerdict::Unavailable(why) => {
            assert!(
                matches!(why, NoRoot::Unreadable | NoRoot::Damaged),
                "{why:?} from a correct writer: {log}"
            );
            assert!(!usable(shown[0]) && !usable(shown[1]), "{log}");
            return;
        }
        RootVerdict::Use { side, rollback } => (side as usize, rollback),
    };
    let (s, o) = (side, 1 - side);
    let hs = slots[s].held.unwrap();
    assert!(usable(shown[s]), "{log}");
    let Some(r) = rollback else {
        let ho = slots[o].held.unwrap();
        assert!(usable(shown[o]), "{log}");
        assert!(
            (hs.version, hs.generation) > (ho.version, ho.generation),
            "{log}"
        );
        return;
    };
    assert!(!usable(shown[o]), "a usable pair reported: {log}");
    let Some(ho) = slots[o].held else {
        assert!(!matches!(r.loss, Loss::Lost(_)), "{log}");
        return;
    };
    if ho.acked && ho.state != hs.state && ho.version > hs.version {
        // An acknowledged commit is gone: always reported, by its
        // version.
        assert!(
            matches!(r.loss, Loss::Lost(v) | Loss::PossiblyLost(v) if v == ho.version),
            "{r:?} for a lost {ho:?}: {log}"
        );
    }
    if let Loss::Lost(v) = r.loss {
        assert!(
            ho.version > hs.version && v <= ho.version,
            "Lost({v}) for {ho:?} opposite {hs:?}: {log}"
        );
    }
    if slots[o].cond == Cond::Tree {
        assert_eq!(r.cause, RollbackCause::Decayed, "{log}");
    }
    if !ho.acked && slots[o].cond == Cond::Payload && last == Some(ho.owner) {
        assert_eq!(r.cause, RollbackCause::UncleanStop, "{log}");
    }
    if r.cause == RollbackCause::UncleanStop {
        assert_eq!(
            Some(ho.owner),
            last,
            "UncleanStop for a slot the last open did not write: {log}"
        );
        assert!(
            !(ho.acked && slots[o].cond == Cond::Tree),
            "UncleanStop for a whole root: {log}"
        );
    }
}

/// What a writer was told, and what every open must then show: the
/// versions acknowledged (a commit returned, an accept's stamp, a root an
/// open found durable) with the state each names, the latest of them, and
/// the highest version any write was ever given.
#[derive(Debug, Clone)]
pub struct Truth {
    states: BTreeMap<u64, u64>,
    latest: (u64, u64),
    issued: u64,
}

impl Truth {
    /// A region provisioned at `version` naming `state`.
    #[must_use]
    pub fn new(version: u64, state: u64) -> Self {
        let mut states = BTreeMap::new();
        let _ = states.insert(version, state);
        Self {
            states,
            latest: (version, state),
            issued: version,
        }
    }

    /// A write is given `version` (whether or not it lands).
    pub fn issue(&mut self, version: u64) {
        self.issued = self.issued.max(version);
    }

    /// `version`, naming `state`, is durable and the writer knows it: a
    /// number never names two states, and versions never go back.
    pub fn acked(&mut self, version: u64, state: u64, log: &str) {
        self.issue(version);
        if let Some(&was) = self.states.get(&version) {
            assert_eq!(
                was, state,
                "version {version} reused for another state: {log}"
            );
        }
        assert!(
            version >= self.latest.0,
            "version {version} acknowledged after {:?}: {log}",
            self.latest
        );
        let _ = self.states.insert(version, state);
        self.latest = (version, state);
    }

    /// The state `version` names, if acknowledged.
    #[must_use]
    pub fn state_of(&self, version: u64) -> Option<u64> {
        self.states.get(&version).copied()
    }

    /// The latest acknowledged version and its state.
    #[must_use]
    pub fn latest(&self) -> (u64, u64) {
        self.latest
    }

    /// An open uses a root of `version` naming `state` and reports
    /// `rollback`, after a stop that was `clean` or not:
    /// - a later acknowledged state is never lost unreported: it is named,
    ///   by its version, as lost or possibly lost;
    /// - a version reported lost or possibly lost lies above the root
    ///   used, and one reported lost was given to a write;
    /// - the root used names the state its version was acknowledged with;
    /// - `UncleanStop` only after an unclean stop.
    pub fn check_open(
        &self,
        version: u64,
        state: u64,
        rollback: Option<Rollback>,
        clean: bool,
        log: &str,
    ) {
        if let Some(was) = self.state_of(version) {
            assert_eq!(was, state, "version {version} serves another state: {log}");
        }
        let (lv, ls) = self.latest;
        if lv > version && ls != state {
            let r = rollback.unwrap_or_else(|| {
                panic!("acknowledged version {lv} lost unreported (used {version}): {log}")
            });
            assert!(
                matches!(r.loss, Loss::Lost(v) | Loss::PossiblyLost(v) if v == lv),
                "{r:?} for a lost acknowledged {lv} (used {version}): {log}"
            );
        }
        if let Some(r) = rollback {
            match r.loss {
                // A slot of unknown age may be named one above, given or not.
                Loss::PossiblyLost(v) => assert!(v > version, "{r:?} with {version} used: {log}"),
                Loss::Lost(v) => assert!(
                    v > version && v <= self.issued,
                    "{r:?} with {version} used, {} the highest given: {log}",
                    self.issued
                ),
                Loss::NoneLost => {}
            }
            if clean {
                assert_eq!(
                    r.cause,
                    RollbackCause::Decayed,
                    "UncleanStop after a clean stop: {log}"
                );
            }
        }
    }
}
