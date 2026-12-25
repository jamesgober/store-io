//! Per-region admission, so recycle and release never race a write.
//!
//! Every data operation on a region holds a [`Pass`] for its whole I/O.
//! Recycling or releasing the region first *retires* it (no new pass is
//! issued) and then waits until every pass in flight has been returned, so
//! no write of an old generation can land after the region's header says the
//! generation is over, and no read returns bytes of a generation it does not
//! belong to.
//!
//! An operation announces itself (increments `active`) and then reads the
//! state; retiring sets the state and then reads `active`. Every one of these
//! accesses is a read-modify-write (a read is `fetch_add(0)`): the
//! read-modify-writes of one location are totally ordered and each
//! synchronises with the one it reads from, so either the operation sees the
//! retirement and backs out, or the retirer sees the operation and waits for
//! it. This holds under acquire-release alone, without relying on
//! sequentially consistent loads (which loom does not model). The wait is on
//! a condition variable signalled by the last operation out; there is no
//! timer.

use std::sync::{Arc, PoisonError};

#[cfg(loom)]
use loom::sync::{Condvar, Mutex};
#[cfg(not(loom))]
use std::sync::{Condvar, Mutex};

use crate::sync::{AtomicU64, Ordering};
use crate::test_hook::{self, Step};

/// The region is live.
const LIVE: u64 = 0;
/// The region was recycled: this state belongs to an older generation.
const RECYCLED: u64 = 1;
/// The region was released.
const RELEASED: u64 = 2;

/// Why a retired region refused an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retired {
    /// A newer generation exists.
    Recycled,
    /// The region was released.
    Released,
}

/// What a retirement turns the region into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retire {
    Recycle,
    Release,
}

/// Admission control for one region.
#[derive(Debug)]
pub(crate) struct Gate {
    active: AtomicU64,
    state: AtomicU64,
    lock: Mutex<()>,
    idle: Condvar,
}

/// Proof that an operation was admitted; returned on drop.
#[must_use]
pub(crate) struct Pass<'a> {
    gate: &'a Gate,
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        self.gate.leave();
    }
}

/// Something admitted through a [`Gate`]: what an [`OwnedPass`] keeps alive.
pub(crate) trait Gated {
    fn gate(&self) -> &Gate;
}

impl Gated for Gate {
    fn gate(&self) -> &Gate {
        self
    }
}

/// A [`Pass`] that owns what it was admitted to, for an operation whose I/O
/// outlives the call that admitted it (the engine-layer `Submitter`, D-098).
/// It keeps the region alive and counted in its gate until dropped, so a
/// recycle or release waits for it exactly as for a borrowed pass.
#[must_use]
pub(crate) struct OwnedPass<T: Gated> {
    held: Arc<T>,
}

impl<T: Gated> OwnedPass<T> {
    /// Admits one operation on `held`, or says why it no longer takes any.
    pub(crate) fn enter(held: &Arc<T>) -> Result<Self, Retired> {
        held.gate().admit()?;
        Ok(Self {
            held: Arc::clone(held),
        })
    }

    /// What the pass was admitted to.
    pub(crate) fn get(&self) -> &Arc<T> {
        &self.held
    }
}

impl<T: Gated> Drop for OwnedPass<T> {
    fn drop(&mut self) {
        self.held.gate().leave();
    }
}

fn retired(state: u64) -> Retired {
    if state == RELEASED {
        Retired::Released
    } else {
        Retired::Recycled
    }
}

impl Gate {
    pub(crate) fn new() -> Self {
        Self {
            active: AtomicU64::new(0),
            state: AtomicU64::new(LIVE),
            lock: Mutex::new(()),
            idle: Condvar::new(),
        }
    }

    /// Admits one operation, or says why the region no longer takes any.
    pub(crate) fn enter(&self) -> Result<Pass<'_>, Retired> {
        self.admit()?;
        Ok(Pass { gate: self })
    }

    /// Counts one operation in; the caller must [`Self::leave`] exactly once
    /// on success (a [`Pass`] or an [`OwnedPass`] does).
    fn admit(&self) -> Result<(), Retired> {
        let _was = self.active.fetch_add(1, Ordering::AcqRel);
        match self.state.fetch_add(0, Ordering::AcqRel) {
            LIVE => Ok(()),
            s => {
                self.leave();
                Err(retired(s))
            }
        }
    }

    /// Whether the region is retired, and how (no admission).
    pub(crate) fn check(&self) -> Result<(), Retired> {
        match self.state.load(Ordering::SeqCst) {
            LIVE => Ok(()),
            s => Err(retired(s)),
        }
    }

    /// Whether the region is retired, checked without a pass by a caller
    /// whose I/O holds none (a read stream's, R5.5): a read-modify-write of
    /// the state word, ordered with `retire`'s write as a load would not be,
    /// so a check that passes after a read completed proves no retire began
    /// before it (or one was restored before anything changed on disk).
    pub(crate) fn live(&self) -> Result<(), Retired> {
        match self.state.fetch_add(0, Ordering::AcqRel) {
            LIVE => Ok(()),
            s => Err(retired(s)),
        }
    }

    fn leave(&self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1
            && self.state.fetch_add(0, Ordering::AcqRel) != LIVE
        {
            let _guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
            self.idle.notify_all();
        }
    }

    /// Refuses new operations and waits for every one in flight to finish.
    /// Must not be called while the caller holds a [`Pass`] of this gate.
    ///
    /// # Errors
    ///
    /// The region was already retired (by another recycle or release).
    #[cfg(test)]
    pub(crate) fn retire(&self, how: Retire) -> Result<(), Retired> {
        self.close(how)?;
        self.drain();
        Ok(())
    }

    /// The first half of [`Self::retire`]: refuses new operations, waiting
    /// for none. A read-modify-write of the state word, so a caller that
    /// then reads something an admitted operation set (the combining claim,
    /// R5.8) sees it, or that operation's own check of the state with
    /// [`Self::live`] sees this.
    ///
    /// # Errors
    ///
    /// The region was already retired.
    pub(crate) fn close(&self, how: Retire) -> Result<(), Retired> {
        let to = match how {
            Retire::Recycle => RECYCLED,
            Retire::Release => RELEASED,
        };
        let _was_live = self
            .state
            .compare_exchange(LIVE, to, Ordering::AcqRel, Ordering::Acquire)
            .map_err(retired)?;
        Ok(())
    }

    /// The second half of [`Self::retire`]: waits for every operation in
    /// flight to finish. Must not be called while the caller holds a
    /// [`Pass`] of this gate.
    pub(crate) fn drain(&self) {
        // Before the lock: a test parked here holds nothing a pass's drop
        // needs.
        test_hook::step(Step::RecycleDraining);
        let mut guard = self.lock.lock().unwrap_or_else(PoisonError::into_inner);
        while self.active.fetch_add(0, Ordering::AcqRel) != 0 {
            guard = self
                .idle
                .wait(guard)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(guard);
        test_hook::step(Step::RecycleDrained);
    }

    /// Takes back a retirement that failed before anything changed on disk.
    pub(crate) fn restore(&self) {
        self.state.store(LIVE, Ordering::SeqCst);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn test_retire_waits_for_every_pass_and_refuses_new_ones() {
        let gate = Arc::new(Gate::new());
        let pass = gate.enter();
        assert!(pass.is_ok());
        let retirer = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || gate.retire(Retire::Recycle))
        };
        // The retirer cannot finish while the pass is held.
        while gate.check().is_ok() {
            std::thread::yield_now();
        }
        assert_eq!(gate.enter().err(), Some(Retired::Recycled));
        // Correct code can never finish while the pass is held; a retirer
        // that does not wait finishes within microseconds.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!retirer.is_finished(), "retire returned with a pass held");
        drop(pass);
        assert_eq!(retirer.join().ok(), Some(Ok(())));
        assert_eq!(gate.retire(Retire::Release), Err(Retired::Recycled));
        gate.restore();
        assert!(gate.enter().is_ok());
    }

    #[test]
    fn test_an_owned_pass_holds_a_retirement_until_dropped() {
        let gate = Arc::new(Gate::new());
        let pass = OwnedPass::enter(&gate);
        assert!(pass.is_ok());
        let retirer = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || gate.retire(Retire::Release))
        };
        while gate.check().is_ok() {
            std::thread::yield_now();
        }
        assert!(OwnedPass::enter(&gate).is_err());
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !retirer.is_finished(),
            "retire returned with an owned pass held"
        );
        drop(pass);
        assert_eq!(retirer.join().ok(), Some(Ok(())));
    }

    #[test]
    fn test_released_gate_reports_release() {
        let gate = Gate::new();
        assert_eq!(gate.retire(Retire::Release), Ok(()));
        assert_eq!(gate.enter().err(), Some(Retired::Released));
        assert_eq!(gate.check(), Err(Retired::Released));
    }
}

#[cfg(all(test, loom))]
mod loom_tests {
    use super::*;
    use loom::sync::Arc;
    use loom::sync::atomic::AtomicBool;

    /// An operation racing a retirement either backs out or is waited for:
    /// it never runs after the retirement completes.
    #[test]
    fn loom_no_operation_outlives_a_retirement() {
        loom::model(|| {
            let gate = Arc::new(Gate::new());
            let retired = Arc::new(AtomicBool::new(false));
            let op = {
                let gate = Arc::clone(&gate);
                let retired = Arc::clone(&retired);
                loom::thread::spawn(move || {
                    if let Ok(pass) = gate.enter() {
                        assert!(!retired.load(Ordering::SeqCst), "ran after retirement");
                        drop(pass);
                    }
                })
            };
            if gate.retire(Retire::Recycle).is_ok() {
                retired.store(true, Ordering::SeqCst);
            }
            let _joined = op.join();
        });
    }

    /// A check without a pass (`Gate::live`, a read stream's) after its read
    /// completed: if the read could have seen a change made after a retire
    /// completed, the check sees the retire. A load in its place could
    /// read the state as it was before the retire.
    #[test]
    fn loom_a_live_check_never_passes_a_completed_retire() {
        loom::model(|| {
            let gate = std::sync::Arc::new(Gate::new());
            let changed = Arc::new(AtomicBool::new(false));
            let reader = {
                let gate = std::sync::Arc::clone(&gate);
                let changed = Arc::clone(&changed);
                loom::thread::spawn(move || {
                    // The read completes, seeing the media as it is.
                    let saw_new = changed.load(Ordering::Relaxed);
                    if gate.live().is_ok() {
                        assert!(!saw_new, "a live check passed a completed retire");
                    }
                })
            };
            if gate.retire(Retire::Recycle).is_ok() {
                // Something on disk changes only after the retire completes.
                changed.store(true, Ordering::Relaxed);
            }
            let _joined = reader.join();
        });
    }

    /// The same for an owned pass, admitted on one thread and finished on
    /// another, as a submitter's operation may be (admitted at submission,
    /// released when its completion is processed).
    #[test]
    fn loom_no_owned_pass_outlives_a_retirement() {
        loom::model(|| {
            let gate = std::sync::Arc::new(Gate::new());
            let retired = Arc::new(AtomicBool::new(false));
            let op = {
                let gate = std::sync::Arc::clone(&gate);
                let retired = Arc::clone(&retired);
                loom::thread::spawn(move || {
                    let admitted = OwnedPass::enter(&gate);
                    let finisher = loom::thread::spawn(move || {
                        if let Ok(pass) = admitted {
                            assert!(!retired.load(Ordering::SeqCst), "ran after retirement");
                            drop(pass);
                        }
                    });
                    let _joined = finisher.join();
                })
            };
            if gate.retire(Retire::Recycle).is_ok() {
                retired.store(true, Ordering::SeqCst);
            }
            let _joined = op.join();
        });
    }
}
