//! What a live region's writes depend on besides its gate: whether the
//! version in use may be an older one, and whether the append position is
//! known. Each is set by one thread and read by others without a lock, so
//! each setting is a release and each reading an acquire: a thread that sees
//! the doubt settled, or the position known, also sees everything done
//! before (the header in use, the frontier and the epoch the position was
//! recorded with).

use crate::sync::{AtomicBool, Ordering};

/// The two flags of a [`crate::store::LiveRegion`].
#[derive(Debug)]
pub(crate) struct Footing {
    in_doubt: AtomicBool,
    positioned: AtomicBool,
}

impl Footing {
    pub(crate) fn new(in_doubt: bool, positioned: bool) -> Self {
        Self {
            in_doubt: AtomicBool::new(in_doubt),
            positioned: AtomicBool::new(positioned),
        }
    }

    /// The header pair's other copy may have held a newer version than the
    /// one in use, and nothing settled that since (`may_be_older`).
    pub(crate) fn in_doubt(&self) -> bool {
        self.in_doubt.load(Ordering::Acquire)
    }

    /// Says so, or that it is settled: after the header write that did it.
    pub(crate) fn set_doubt(&self, in_doubt: bool) {
        self.in_doubt.store(in_doubt, Ordering::Release);
    }

    /// Append regions: whether the append position is known (true when
    /// provisioned in this process; after a reopen, only after `resume_at`).
    pub(crate) fn positioned(&self) -> bool {
        self.positioned.load(Ordering::Acquire)
    }

    /// The append position is known: after it was recorded.
    pub(crate) fn set_positioned(&self) {
        self.positioned.store(true, Ordering::Release);
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::sync::atomic::AtomicU64;

    // What the flags stand for (the header in use, the position recorded) is
    // written and read `Relaxed` here, so that only the flags' own orders
    // can make it seen.
    const NEW: Ordering = Ordering::Relaxed;

    fn data() -> AtomicU64 {
        AtomicU64::new(0)
    }

    /// `accept_older` on one thread, `recover` on a second, an append on a
    /// third: whoever is let through sees the settled header, and an append
    /// the recorded position too, whichever thread it learned it from.
    #[test]
    fn loom_whoever_sees_a_doubt_settled_sees_what_settled_it() {
        loom::model(|| {
            let shared = Arc::new((Footing::new(true, false), data(), data()));
            let accept = {
                let s = Arc::clone(&shared);
                loom::thread::spawn(move || {
                    let (footing, header, _) = &*s;
                    header.store(7, NEW);
                    footing.set_doubt(false);
                })
            };
            let resume = {
                let s = Arc::clone(&shared);
                loom::thread::spawn(move || {
                    let (footing, header, position) = &*s;
                    if !footing.in_doubt() {
                        assert_eq!(header.load(NEW), 7);
                        position.store(4096, NEW);
                        footing.set_positioned();
                    }
                })
            };
            let (footing, header, position) = &*shared;
            if footing.positioned() {
                assert!(!footing.in_doubt(), "positioned, and still in doubt");
                assert_eq!((header.load(NEW), position.load(NEW)), (7, 4096));
            }
            accept.join().unwrap();
            resume.join().unwrap();
        });
    }

    /// A slot's commit that ended unknown, and the next one that settled it:
    /// a reader that sees no doubt after it was raised sees the new version.
    #[test]
    fn loom_a_doubt_raised_again_is_settled_by_the_next_commit() {
        loom::model(|| {
            let shared = Arc::new((Footing::new(true, true), data()));
            let commit = {
                let s = Arc::clone(&shared);
                loom::thread::spawn(move || {
                    s.0.set_doubt(true);
                    s.1.store(2, NEW);
                    s.0.set_doubt(false);
                })
            };
            if !shared.0.in_doubt() {
                assert_eq!(shared.1.load(NEW), 2);
            }
            commit.join().unwrap();
        });
    }
}
