//! The flush domain's tests (D-047, D-124).

use super::*;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::time::Duration;

use store_io_core::error::OsErrorSource;

const EIO: OsError = OsError {
    code: 5,
    source: OsErrorSource::Sim,
};

const LONG: Duration = Duration::from_secs(10);

/// Waits until `n` followers are parked: a follower registers under
/// the slot lock and releases it only by waiting, so seeing the count
/// under the lock proves they are waiting.
fn until_waiting(d: &Domain, n: u32) {
    let start = std::time::Instant::now();
    while d.waiting() < n {
        assert!(start.elapsed() < LONG, "never registered");
        std::thread::yield_now();
    }
}

/// A follower waiting behind a leader is woken when leadership is given
/// back (the leader notifies only when a follower is registered), and a
/// lone barrier registers nobody.
#[test]
fn test_a_waiting_follower_is_woken_when_the_leader_returns() {
    let d = Arc::new(Domain::new());
    assert!(d.hold_leadership());
    let need = d.ticket();
    let (tx, rx) = mpsc::channel();
    let follower = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let r = d.barrier(need, |_, _| Ok(()));
            let _sent = tx.send(r.is_ok());
        })
    };
    until_waiting(&d, 1);
    d.drop_leadership();
    assert_eq!(
        rx.recv_timeout(LONG),
        Ok(true),
        "the follower was never woken"
    );
    assert!(follower.join().is_ok(), "the follower panicked");
    assert_eq!(d.waiting(), 0);
    // A lone barrier leads and registers nobody.
    let need = d.ticket();
    assert!(d.barrier(need, |_, _| Ok(())).is_ok());
    assert_eq!(d.waiting(), 0);
}

/// A flush that panics poisons the domain and gives its slot back:
/// later barriers fail at once instead of waiting for a leader that is
/// gone.
#[test]
fn test_a_panicking_flush_poisons_and_releases_leadership() {
    let d = Domain::new();
    let need = d.ticket();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _r = d.barrier(need, |_, _| panic!("the flush panicked"));
    }));
    assert!(r.is_err());
    assert!(
        d.poisoned().is_some(),
        "a flush of unknown outcome did not poison"
    );
    let need = d.ticket();
    assert!(matches!(
        d.barrier(need, |_, _| Ok(())),
        Err(Error::Poisoned { .. })
    ));
}

#[test]
fn test_lone_barrier_issues_exactly_one_flush() {
    let d = Domain::new();
    let mut calls = 0;
    let need = d.ticket();
    assert!(
        d.barrier(need, |_, _| {
            calls += 1;
            Ok(())
        })
        .is_ok()
    );
    assert_eq!(calls, 1);
    // The same need is now satisfied without another flush.
    assert!(d.barrier(need, |_, _| Err(Some(EIO))).is_ok());
    assert_eq!(
        d.stats(),
        DomainStats {
            flushes: 1,
            joined: 1,
            led: 1,
            already_durable: 0,
            peak_in_flight: 1,
            out_of_order: 0,
        }
    );
}

#[test]
fn test_ticket_taken_after_a_flush_needs_the_next_flush() {
    let d = Domain::new();
    assert!(d.barrier(d.ticket(), |_, _| Ok(())).is_ok());
    let mut calls = 0;
    assert!(
        d.barrier(d.ticket(), |_, _| {
            calls += 1;
            Ok(())
        })
        .is_ok()
    );
    assert_eq!(calls, 1, "a write completing after flush 1 needs flush 2");
}

#[test]
fn test_failed_flush_poisons_and_is_never_retried() {
    let d = Domain::new();
    let r = d.barrier(d.ticket(), |_, _| Err(Some(EIO)));
    assert!(matches!(
        r,
        Err(Error::DurabilityUnknown {
            op: Op::FlushData,
            ..
        })
    ));
    let mut calls = 0;
    let r = d.barrier(d.ticket(), |_, _| {
        calls += 1;
        Ok(())
    });
    assert!(matches!(r, Err(Error::Poisoned { .. })));
    assert_eq!(calls, 0, "a poisoned domain must never flush again");
}

#[test]
fn test_satisfied_barrier_keeps_its_result_after_later_poison() {
    let d = Domain::new();
    let need = d.ticket();
    assert!(d.barrier(need, |_, _| Ok(())).is_ok());
    let _ = d.barrier(d.ticket(), |_, _| Err(Some(EIO)));
    assert!(
        d.barrier(need, |_, _| Ok(())).is_ok(),
        "already-durable data stays durable"
    );
}

#[test]
fn test_explicit_poison_wakes_and_fails_followers() {
    let d = Arc::new(Domain::new());
    d.poison(FirstCause {
        op: None,
        raw: None,
    });
    assert!(matches!(
        d.barrier(d.ticket(), |_, _| Ok(())),
        Err(Error::Poisoned { .. })
    ));
}

/// Two slots: flush 2 finishes first, but a barrier needing it is not
/// satisfied until flush 1 (issued earlier, still running) has
/// succeeded too.
#[test]
fn test_a_later_flush_finishing_first_waits_for_the_earlier_one() {
    let d = Arc::new(Domain::with_slots(2));
    let (go, wait_go) = mpsc::channel::<()>();
    let (started, on_start) = mpsc::channel::<usize>();
    let first = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let need = d.ticket();
            d.barrier(need, |slot, _| {
                let _sent = started.send(slot);
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
                Ok(())
            })
        })
    };
    assert_eq!(
        on_start.recv_timeout(LONG),
        Ok(1),
        "flush 1 on the highest slot"
    );
    // A write completed now needs flush 2, which leads on slot 0.
    let need = d.ticket();
    assert_eq!(need, 2);
    let (tx, rx) = mpsc::channel();
    let second = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let mut slot_used = None;
            let r = d.barrier(need, |slot, _| {
                slot_used = Some(slot);
                Ok(())
            });
            let _sent = tx.send((r.is_ok(), slot_used));
        })
    };
    until_waiting(&d, 1);
    assert_eq!(d.done.load(Ordering::SeqCst), 0, "flush 1 is unfinished");
    assert!(rx.try_recv().is_err(), "satisfied before flush 1 finished");
    let _sent = go.send(());
    assert_eq!(rx.recv_timeout(LONG), Ok((true, Some(0))));
    assert!(matches!(first.join(), Ok(Ok(()))));
    assert!(second.join().is_ok());
    assert_eq!(d.done.load(Ordering::SeqCst), 2);
}

/// Two slots: flush 2 succeeds, then flush 1 (issued earlier) fails: the
/// barrier waiting on flush 2 is poisoned, never satisfied.
#[test]
fn test_an_earlier_flush_failing_poisons_a_later_success() {
    let d = Arc::new(Domain::with_slots(2));
    let (go, wait_go) = mpsc::channel::<()>();
    let (started, on_start) = mpsc::channel::<()>();
    let first = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let need = d.ticket();
            d.barrier(need, |_, _| {
                let _sent = started.send(());
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
                Err(Some(EIO))
            })
        })
    };
    assert_eq!(on_start.recv_timeout(LONG), Ok(()));
    let need = d.ticket();
    let second = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || d.barrier(need, |_, _| Ok(())))
    };
    until_waiting(&d, 1);
    let _sent = go.send(());
    assert!(matches!(
        first.join(),
        Ok(Err(Error::DurabilityUnknown { .. }))
    ));
    assert!(matches!(second.join(), Ok(Err(Error::Poisoned { .. }))));
    assert_eq!(d.done.load(Ordering::SeqCst), 0);
}

/// A barrier that can flush only through the main handle waits for slot
/// 0, even with another slot free.
#[test]
fn test_a_main_handle_barrier_leads_only_on_slot_zero() {
    let d = Arc::new(Domain::with_slots(2));
    let (go, wait_go) = mpsc::channel::<()>();
    let (inside, on_inside) = mpsc::channel::<()>();
    // Slot 0 held (a full flush of the main handle); slot 1 free.
    let full = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            d.exclusive_main(|| {
                let _sent = inside.send(());
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
            });
        })
    };
    assert_eq!(on_inside.recv_timeout(LONG), Ok(()));
    let need = d.ticket();
    let (tx, rx) = mpsc::channel();
    let main = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let r = d.barrier_main(need, || Ok(()));
            let _sent = tx.send(r.is_ok());
        })
    };
    until_waiting(&d, 1);
    assert_eq!(d.stats().flushes, 0, "led on slot 1 while slot 0 was held");
    let _sent = go.send(());
    assert_eq!(rx.recv_timeout(LONG), Ok(true));
    assert!(full.join().is_ok());
    assert!(main.join().is_ok());
    assert_eq!(d.stats().flushes, 1);
}

/// Model: a "write" completes at a moment; a flush covers every write
/// completed before the flush started. Each thread checks that a flush
/// it waited for started after its write completed, and that every
/// flush up to it finished first, with one slot and with four.
#[test]
fn test_concurrent_barriers_share_flushes_and_never_cover_late_writes() {
    for slots in [1, 4] {
        let d = Arc::new(Domain::with_slots(slots));
        let clock = Arc::new(AtomicUsize::new(0));
        // (flush number, started at, finished at)
        let flushes = Arc::new(Mutex::new(Vec::<(u64, usize, usize)>::new()));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let (d, clock, log) = (Arc::clone(&d), Arc::clone(&clock), Arc::clone(&flushes));
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        let completed_at = clock.fetch_add(1, Ordering::SeqCst);
                        let need = d.ticket();
                        let r = d.barrier(need, |_, k| {
                            let started = clock.fetch_add(1, Ordering::SeqCst);
                            // A flush takes time, as a real one does, so
                            // the barriers overlap even on a loaded
                            // machine.
                            std::thread::sleep(Duration::from_micros(100));
                            let finished = clock.fetch_add(1, Ordering::SeqCst);
                            log.lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .push((k, started, finished));
                            Ok(())
                        });
                        assert!(r.is_ok());
                        let returned = clock.fetch_add(1, Ordering::SeqCst);
                        let log = log
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let Some(&(_, started, _)) = log.iter().find(|f| f.0 == need) else {
                            panic!("flush {need} never ran");
                        };
                        assert!(
                            started > completed_at,
                            "covering flush started before the write completed"
                        );
                        for n in 1..=need {
                            let f = log.iter().find(|f| f.0 == n);
                            assert!(
                                f.is_some_and(|f| f.2 < returned),
                                "flush {n} unfinished when barrier {need} returned"
                            );
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            assert!(h.join().is_ok());
        }
        let s = d.stats();
        assert_eq!(s.led as usize + s.joined as usize, 16 * 200);
        assert!(s.peak_in_flight <= slots as u64);
        assert!(
            slots == 1 || s.peak_in_flight > 1,
            "four slots never overlapped"
        );
        assert!(
            s.flushes < 16 * 200,
            "concurrent barriers must share flushes ({} flushes, {slots} slots)",
            s.flushes
        );
    }
}

/// A domain poisoned while a flush runs (a failed write elsewhere) keeps
/// that flush's success out: its barrier is poisoned, and `done` stays.
#[test]
fn test_a_flush_finishing_after_poison_satisfies_nothing() {
    let d = Domain::new();
    let need = d.ticket();
    let r = d.barrier(need, |_, _| {
        d.poison(FirstCause {
            op: Some(Op::Write),
            raw: None,
        });
        Ok(())
    });
    assert!(matches!(r, Err(Error::Poisoned { .. })), "{r:?}");
    assert_eq!(d.done.load(Ordering::SeqCst), 0);
}

/// Behind one unfinished flush, at most `WINDOW` flushes are issued: the
/// successes kept above `done` fit their mask, so no later flush can be
/// mistaken for the unfinished one. When it finishes, every barrier is
/// satisfied.
#[test]
fn test_flushes_behind_an_unfinished_one_stay_within_the_window() {
    let d = Arc::new(Domain::with_slots(2));
    let (go, wait_go) = mpsc::channel::<()>();
    let (started, on_start) = mpsc::channel::<()>();
    let first = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let need = d.ticket();
            d.barrier(need, |_, _| {
                let _sent = started.send(());
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
                Ok(())
            })
        })
    };
    assert_eq!(on_start.recv_timeout(LONG), Ok(()));
    let mut later = Vec::new();
    for i in 1..=70u64 {
        let d2 = Arc::clone(&d);
        later.push(std::thread::spawn(move || {
            let need = d2.ticket();
            (need, d2.barrier(need, |_, _| Ok(())))
        }));
        // Until it is parked: after its own flush, or behind the window.
        until_waiting(&d, i as u32);
    }
    // `issued - done` never reached past the window: flush 1 and 31 more.
    assert_eq!(d.stats().flushes, WINDOW, "issued past the window");
    // The next flush's barrier waits behind the window as the designate,
    // and is woken to lead it when flush 1 finishes.
    assert_eq!(d.lock().designate, Some(WINDOW + 1));
    let _sent = go.send(());
    assert!(matches!(first.join(), Ok(Ok(()))));
    for h in later {
        let (need, r) = h.join().unwrap_or((
            0,
            Err(Error::Poisoned {
                first: FirstCause {
                    op: None,
                    raw: None,
                },
            }),
        ));
        assert!(r.is_ok(), "barrier {need}: {r:?}");
        assert!(d.done.load(Ordering::SeqCst) >= need);
    }
}

/// A full flush of the main handle waits for slot 0 and holds it: a barrier
/// that needs a flush leads on another slot meanwhile, and slot 0 is free
/// again afterwards, even when the flush panics.
#[test]
fn test_exclusive_main_holds_slot_zero() {
    let d = Arc::new(Domain::with_slots(2));
    let (go, wait_go) = mpsc::channel::<()>();
    let (inside, on_inside) = mpsc::channel::<()>();
    let full = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            d.exclusive_main(|| {
                let _sent = inside.send(());
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
            });
        })
    };
    assert_eq!(on_inside.recv_timeout(LONG), Ok(()));
    assert_eq!(d.lock().busy & 1, 1, "slot 0 not held");
    let mut slot_used = None;
    assert!(
        d.barrier(d.ticket(), |slot, _| {
            slot_used = Some(slot);
            Ok(())
        })
        .is_ok()
    );
    assert_eq!(slot_used, Some(1), "led on slot 0 while it was held");
    let _sent = go.send(());
    assert!(full.join().is_ok());
    // Checked without waiting, so slot 0 left held fails the test at once.
    assert_eq!(d.lock().busy & 1, 0, "slot 0 stayed held");
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        d.exclusive_main(|| panic!("the full flush panicked"));
    }));
    assert!(r.is_err());
    assert_eq!(d.lock().busy & 1, 0, "slot 0 stayed held after a panic");
    // On a thread, so slot 0 left held fails the test instead of hanging it.
    let (tx, rx) = mpsc::channel();
    let after = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let _sent = tx.send(d.barrier_main(d.ticket(), || Ok(())).is_ok());
        })
    };
    assert_eq!(rx.recv_timeout(LONG), Ok(true), "slot 0 stayed held");
    assert!(after.join().is_ok());
}

/// A full flush of the main handle waits while a data leader flushes on
/// slot 0, and runs once it has finished.
#[test]
fn test_exclusive_main_waits_for_a_data_flush_on_slot_zero() {
    let d = Arc::new(Domain::with_slots(2));
    // Two data leaders, flushing at once: the first on slot 1, the second
    // on slot 0.
    let mut leaders = Vec::new();
    let mut gos = Vec::new();
    for expect in [1usize, 0] {
        let (go, wait_go) = mpsc::channel::<()>();
        let (started, on_start) = mpsc::channel::<usize>();
        let d2 = Arc::clone(&d);
        leaders.push(std::thread::spawn(move || {
            let need = d2.ticket();
            d2.barrier(need, |slot, _| {
                let _sent = started.send(slot);
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
                Ok(())
            })
        }));
        assert_eq!(on_start.recv_timeout(LONG), Ok(expect));
        gos.push(go);
    }
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (full_done, on_full) = mpsc::channel();
    let full = {
        let (d, ran) = (Arc::clone(&d), Arc::clone(&ran));
        std::thread::spawn(move || {
            d.exclusive_main(|| ran.store(true, Ordering::SeqCst));
            let _sent = full_done.send(());
        })
    };
    until_waiting(&d, 1);
    assert!(!ran.load(Ordering::SeqCst), "ran beside the slot-0 flush");
    for go in gos {
        let _sent = go.send(());
    }
    for l in leaders {
        assert!(matches!(l.join(), Ok(Ok(()))));
    }
    let r = on_full.recv_timeout(LONG);
    if r.is_err() {
        // Wake it before failing, so the test never hangs.
        d.notify();
    }
    assert_eq!(r, Ok(()), "the full flush was never woken");
    assert!(full.join().is_ok());
    assert!(ran.load(Ordering::SeqCst));
}

/// On one slot, a full flush waiting for slot 0 has it before a leader that
/// arrives while it waits: with slot 0 free but the full flush not yet
/// woken, the new barrier leaves the slot to it instead of leading.
#[test]
fn test_a_waiting_full_flush_goes_before_new_leaders() {
    let d = Arc::new(Domain::new());
    let order = Arc::new(Mutex::new(Vec::<&str>::new()));
    let push = |order: &Mutex<Vec<&'static str>>, what| {
        order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(what);
    };
    assert!(d.hold_leadership());
    let (full_done, on_full) = mpsc::channel();
    let (go, wait_go) = mpsc::channel::<()>();
    let full = {
        let (d, order) = (Arc::clone(&d), Arc::clone(&order));
        std::thread::spawn(move || {
            d.exclusive_main(|| {
                push(&order, "full");
                let _released = wait_go.recv_timeout(3 * LONG); // outlasts the test's waits
            });
            let _sent = full_done.send(());
        })
    };
    until_waiting(&d, 1);
    // Slot 0 free again, nobody woken yet: the state the rule is for.
    d.lock().busy = 0;
    let (data_done, on_data) = mpsc::channel();
    let data = {
        let (d, order) = (Arc::clone(&d), Arc::clone(&order));
        std::thread::spawn(move || {
            let r = d.barrier(d.ticket(), |_, _| {
                push(&order, "data");
                Ok(())
            });
            let _sent = data_done.send(r.is_ok());
        })
    };
    // (A sleeper leaves only when a waker moved its word, so the full flush
    // cannot run before the data barrier parks: D-126.)
    until_waiting(&d, 2);
    assert_eq!(
        d.stats().flushes,
        0,
        "led on the slot a full flush waits for"
    );
    d.notify();
    // The full flush now holds slot 0; the data barrier parks behind it, so
    // releasing it always has exactly one waiter to wake.
    until_waiting(&d, 1);
    let _sent = go.send(());
    let (f, r) = (on_full.recv_timeout(LONG), on_data.recv_timeout(LONG));
    if f.is_err() || r.is_err() {
        // Free whatever is stuck before failing, so the test never hangs.
        d.poison(FirstCause {
            op: None,
            raw: None,
        });
        d.drop_leadership();
    }
    assert_eq!((f, r), (Ok(()), Ok(true)));
    assert!(full.join().is_ok());
    assert!(data.join().is_ok());
    let order = order
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(order, ["full", "data"]);
}

/// Counts its wakes, checking each comes with the domain's slot lock free.
struct CountWakes {
    domain: std::sync::Weak<Domain>,
    wakes: std::sync::atomic::AtomicUsize,
}

impl PoisonWaker for CountWakes {
    fn poisoned(&self) {
        if let Some(d) = self.domain.upgrade() {
            assert!(d.state.try_lock().is_ok(), "woken under the slot lock");
        }
        let _n = self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Every way a domain is poisoned wakes its poison wakers, after the slot
/// lock is released: an explicit poison, a failed flush, a panicking one.
/// A waker forgotten is not woken.
#[test]
fn test_every_poisoning_wakes_the_poison_wakers() {
    type Poisoning = fn(&Domain);
    let ways: [Poisoning; 3] = [
        |d| {
            d.poison(FirstCause {
                op: None,
                raw: None,
            });
        },
        |d| {
            let r = d.barrier(d.ticket(), |_, _| Err(None));
            assert!(matches!(r, Err(Error::DurabilityUnknown { .. })));
        },
        |d| {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _r = d.barrier(d.ticket(), |_, _| panic!("the flush panicked"));
            }));
            assert!(r.is_err());
        },
    ];
    for poison in ways {
        let d = Arc::new(Domain::new());
        let w = Arc::new(CountWakes {
            domain: Arc::downgrade(&d),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let gone = Arc::new(CountWakes {
            domain: Arc::downgrade(&d),
            wakes: std::sync::atomic::AtomicUsize::new(0),
        });
        let _key = d.on_poison(Arc::clone(&w) as Arc<dyn PoisonWaker>);
        let forgotten = d.on_poison(Arc::clone(&gone) as Arc<dyn PoisonWaker>);
        d.forget_poison_waker(forgotten);
        poison(&d);
        assert!(d.poisoned().is_some());
        assert_eq!(w.wakes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(gone.wakes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

/// Only a commit-class barrier's entry marks the device's commits active
/// (PLANNING R5.4): a background barrier, leading or joining, never does.
#[test]
fn test_only_a_commit_class_barrier_marks_activity() {
    let r: &'static crate::qos::Registry = Box::leak(Box::new(crate::qos::Registry::new()));
    let at = 1_000_000_000;
    let qos = r.join(
        0,
        &crate::qos::Placement::Keyed {
            identity: store_io_core::identity::DeviceIdentity {
                devices: vec![store_io_core::identity::DeviceId::node(
                    store_io_core::identity::DeviceNode::Sim { device: 1 },
                )],
                complete: true,
            },
            members: Vec::new(),
            fs_device: None,
        },
        crate::qos::QosOptions::default(),
        at,
    );
    let d = Domain::with_slots(1).with_activity(Arc::clone(&qos), Arc::new(move || at), None);
    let need = d.ticket();
    assert!(
        d.barrier_classed(need, IoClass::Background, |_, _| Ok(()))
            .is_ok()
    );
    assert!(
        !qos.active(at),
        "a background barrier marked commits active"
    );
    let need = d.ticket();
    assert!(
        d.barrier_classed(need, IoClass::Commit, |_, _| Ok(()))
            .is_ok()
    );
    assert!(qos.active(at));
}

/// A domain whose store is in a device group of its own, auto-tuned or
/// not, its clock a word the test sets.
fn tuning_domain(autotune: bool) -> (Arc<Domain>, Arc<crate::qos::Qos>, Arc<AtomicU64>) {
    let r: &'static crate::qos::Registry = Box::leak(Box::new(crate::qos::Registry::new()));
    let now = Arc::new(AtomicU64::new(1_000));
    let qos = r.join(
        0,
        &crate::qos::Placement::Keyed {
            identity: store_io_core::identity::DeviceIdentity {
                devices: vec![store_io_core::identity::DeviceId::node(
                    store_io_core::identity::DeviceNode::Sim { device: 1 },
                )],
                complete: true,
            },
            members: Vec::new(),
            fs_device: None,
        },
        crate::qos::QosOptions {
            autotune,
            ..crate::qos::QosOptions::default()
        },
        1_000,
    );
    let clock = Arc::clone(&now);
    let d = Domain::with_slots(1).with_activity(
        Arc::clone(&qos),
        Arc::new(move || clock.load(Ordering::SeqCst)),
        None,
    );
    (Arc::new(d), qos, now)
}

/// Auto-tuning's sample of a commit that leads its flush: from its entry
/// (or, through a flush thread, from the batch's earliest arrival) to the
/// flush's completion; none at all with auto-tuning off.
#[test]
fn test_a_commit_leader_is_timed_from_its_entry_to_its_flush() {
    let (d, qos, now) = tuning_domain(true);
    now.store(1_000, Ordering::SeqCst);
    let need = d.ticket();
    let clock = Arc::clone(&now);
    assert!(
        d.barrier_classed(need, IoClass::Commit, |_, _| {
            clock.store(1_250, Ordering::SeqCst);
            Ok(())
        })
        .is_ok()
    );
    // A flush thread's batch: timed from its earliest arrival, 900.
    let need = d.ticket();
    let clock = Arc::clone(&now);
    assert!(
        d.barrier_classed_from(need, IoClass::Commit, Some(900), |_, _| {
            clock.store(1_400, Ordering::SeqCst);
            Ok(())
        })
        .is_ok()
    );
    // A background barrier with no commit waiting: no sample.
    let need = d.ticket();
    assert!(
        d.barrier_classed(need, IoClass::Background, |_, _| Ok(()))
            .is_ok()
    );
    assert_eq!(qos.samples_written(), [250, 500]);
    assert_eq!(d.earliest.load(Ordering::SeqCst), u64::MAX);
    let (off, q, _now) = tuning_domain(false);
    let need = off.ticket();
    assert!(
        off.barrier_classed(need, IoClass::Commit, |_, _| Ok(()))
            .is_ok()
    );
    assert!(q.samples_written().is_empty(), "auto-tuning off: no sample");
}

/// With a coarse clock, a commit barrier on an untuned store reads the
/// fine clock only when its activity mark is due by the coarse one (never
/// marked, or the stride passed); a tuned one reads it at every barrier,
/// its entry and its sample's end (D-188).
#[test]
fn test_an_untuned_commit_reads_the_fine_clock_only_when_its_mark_is_due() {
    let counted = |autotune: bool| {
        let (_plain, qos, now) = tuning_domain(autotune);
        let reads = Arc::new(AtomicU64::new(0));
        let coarse = Arc::new(AtomicU64::new(0));
        let (clock, counter, tick) = (Arc::clone(&now), Arc::clone(&reads), Arc::clone(&coarse));
        let d = Domain::with_slots(1)
            .with_activity(
                qos,
                Arc::new(move || {
                    let _n = counter.fetch_add(1, Ordering::SeqCst);
                    clock.load(Ordering::SeqCst)
                }),
                None,
            )
            .with_coarse_clock(Some(Arc::new(move || tick.load(Ordering::SeqCst))));
        (d, now, coarse, reads)
    };
    let barrier = |d: &Domain| {
        let need = d.ticket();
        assert!(
            d.barrier_classed(need, IoClass::Commit, |_, _| Ok(()))
                .is_ok()
        );
    };
    let (d, now, coarse, reads) = counted(false);
    now.store(5_000_000, Ordering::SeqCst);
    coarse.store(5_000_000, Ordering::SeqCst);
    barrier(&d);
    assert_eq!(reads.load(Ordering::SeqCst), 1, "never marked: due");
    barrier(&d);
    assert_eq!(reads.load(Ordering::SeqCst), 1, "within the stride");
    // The fine clock past the stride, the coarse one a tick behind: the
    // mark waits for the tick.
    now.store(6_200_000, Ordering::SeqCst);
    barrier(&d);
    assert_eq!(reads.load(Ordering::SeqCst), 1, "deferred by a tick");
    coarse.store(6_000_000, Ordering::SeqCst);
    barrier(&d);
    assert_eq!(reads.load(Ordering::SeqCst), 2, "due by the coarse clock");
    let (d, now, coarse, reads) = counted(true);
    now.store(5_000_000, Ordering::SeqCst);
    coarse.store(5_000_000, Ordering::SeqCst);
    barrier(&d);
    barrier(&d);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        4,
        "tuned: entry and end, each"
    );
}

/// A flush a background barrier leads while a commit waits for it is
/// timed from that commit's entry; the flush before it, issued before the
/// commit arrived, is timed for nobody.
#[test]
fn test_a_background_led_flush_is_timed_from_the_commit_it_covers() {
    let (d, qos, now) = tuning_domain(true);
    let (go, wait_go) = mpsc::channel::<()>();
    let (started, on_start) = mpsc::channel::<()>();
    // Flush 1, a background barrier's, held.
    let first = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let need = d.ticket();
            d.barrier_classed(need, IoClass::Background, |_, _| {
                let _sent = started.send(());
                let _released = wait_go.recv_timeout(3 * LONG);
                Ok(())
            })
        })
    };
    assert_eq!(on_start.recv_timeout(LONG), Ok(()));
    // A background barrier needing flush 2 waits as its designate; its
    // flush completes at 1,000.
    let lead = {
        let (d, clock) = (Arc::clone(&d), Arc::clone(&now));
        std::thread::spawn(move || {
            let need = d.ticket();
            d.barrier_classed(need, IoClass::Background, |_, _| {
                clock.store(1_000, Ordering::SeqCst);
                Ok(())
            })
        })
    };
    until_waiting(&d, 1);
    assert_eq!(d.lock().designate, Some(2));
    // A commit at 300 needing flush 2 waits behind it.
    now.store(300, Ordering::SeqCst);
    let commit = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            let need = d.ticket();
            d.barrier_classed(need, IoClass::Commit, |_, _| Ok(()))
        })
    };
    until_waiting(&d, 2);
    assert_eq!(d.earliest.load(Ordering::SeqCst), 300);
    let _sent = go.send(());
    for h in [first, lead, commit] {
        assert!(matches!(h.join(), Ok(Ok(()))));
    }
    assert_eq!(
        qos.samples_written(),
        [700],
        "flush 2 from the commit's 300 to 1,000"
    );
    assert_eq!(
        d.earliest.load(Ordering::SeqCst),
        u64::MAX,
        "taken by its leader"
    );
}

/// A commit that joins a flush already issued is that flush's: its entry
/// never times a later flush a background barrier leads alone.
#[test]
fn test_a_commit_joining_an_issued_flush_times_no_later_one() {
    let (d, qos, now) = tuning_domain(true);
    let (go, wait_go) = mpsc::channel::<()>();
    let (started, on_start) = mpsc::channel::<()>();
    let need = d.ticket();
    // Flush 1, a background barrier's, held; a commit at 300 needing only
    // flush 1 joins it (no flush to wait for that is not issued).
    let first = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || {
            d.barrier_classed(need, IoClass::Background, |_, _| {
                let _sent = started.send(());
                let _released = wait_go.recv_timeout(3 * LONG);
                Ok(())
            })
        })
    };
    assert_eq!(on_start.recv_timeout(LONG), Ok(()));
    now.store(300, Ordering::SeqCst);
    let joiner = {
        let d = Arc::clone(&d);
        std::thread::spawn(move || d.barrier_classed(need, IoClass::Commit, |_, _| Ok(())))
    };
    until_waiting(&d, 1);
    assert_eq!(d.earliest.load(Ordering::SeqCst), u64::MAX);
    let _sent = go.send(());
    for h in [first, joiner] {
        assert!(matches!(h.join(), Ok(Ok(()))));
    }
    // A background barrier alone on flush 2: nobody's.
    now.store(900, Ordering::SeqCst);
    let need = d.ticket();
    assert!(
        d.barrier_classed(need, IoClass::Background, |_, _| Ok(()))
            .is_ok()
    );
    assert!(
        qos.samples_written().is_empty(),
        "{:?}",
        qos.samples_written()
    );
}

/// A commit-led flush held in flight; a background barrier with the same
/// need joins it (row 48): it waits for that flush, never leads a second
/// one, and counts as joined.
#[test]
fn test_a_background_barrier_joins_a_commit_led_flush() {
    let d = Arc::new(Domain::with_slots(2));
    let (go, wait_go) = mpsc::channel::<()>();
    let (started, on_start) = mpsc::channel::<()>();
    let flushes = Arc::new(AtomicUsize::new(0));
    let need = d.ticket();
    let leader = {
        let (d, flushes) = (Arc::clone(&d), Arc::clone(&flushes));
        std::thread::spawn(move || {
            d.barrier_classed(need, IoClass::Commit, |_, _| {
                let _n = flushes.fetch_add(1, Ordering::SeqCst);
                let _sent = started.send(());
                let _released = wait_go.recv_timeout(3 * LONG);
                Ok(())
            })
        })
    };
    assert_eq!(on_start.recv_timeout(LONG), Ok(()));
    let joined = d.stats().joined;
    let background = {
        let (d, flushes) = (Arc::clone(&d), Arc::clone(&flushes));
        std::thread::spawn(move || {
            d.barrier_classed(need, IoClass::Background, |_, _| {
                let _n = flushes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        })
    };
    until_waiting(&d, 1);
    let _sent = go.send(());
    for h in [leader, background] {
        assert!(matches!(h.join(), Ok(Ok(()))));
    }
    assert_eq!(flushes.load(Ordering::SeqCst), 1, "a second flush");
    let s = d.stats();
    assert_eq!((s.flushes, s.led), (1, 1));
    assert_eq!(s.joined, joined + 1, "the background barrier joined");
}
