//! What another call may do between two steps of a call: a failure once a
//! release is committed, a recycle once a stream's range is admitted.

#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::path::Path;

use store_io_core::error::{Error, FirstCause, Op};
use store_io_engine::test_hook::{self, Step};
use store_io_engine::{Store, StoreOptions};
use store_io_format::slot::{FORMAT_1, FORMAT_2};
use store_io_sim::{SimConfig, SimPlatform};

const DIR: &str = "/db";

type Act = Box<dyn FnOnce()>;

std::thread_local! {
    static AT: RefCell<Option<(Step, Act)>> = const { RefCell::new(None) };
}

fn hook(s: Step) {
    let act = AT.with(|a| {
        let mut a = a.borrow_mut();
        a.take_if(|(at, _)| *at == s).map(|(_, act)| act)
    });
    if let Some(act) = act {
        act();
    }
}

/// Runs `act` once, at this thread's next `s` (every test of this file
/// installs the same hook, so none removes it).
fn at(s: Step, act: impl FnOnce() + 'static) {
    AT.with(|a| *a.borrow_mut() = Some((s, Box::new(act))));
    test_hook::install(Some(hook));
}

fn never_ran() -> bool {
    AT.with(|a| a.borrow_mut().take()).is_some()
}

/// The store poisoned between a release's table commit and its header: the
/// region is gone at the next open, so the call may not answer as one that
/// was refused before it wrote anything.
#[test]
fn test_a_failure_after_a_release_is_committed_does_not_deny_it() {
    for (format, shadow) in [(FORMAT_1, false), (FORMAT_2, false), (FORMAT_2, true)] {
        let what = format!("format {format}, shadow {shadow}");
        let p = SimPlatform::new(SimConfig::volatile(9301));
        let opts = StoreOptions::default().with_container_format(format);
        let s = Store::create(p.clone(), Path::new(DIR), opts.clone()).unwrap();
        let other = s.clone();
        let poison = move || other.poison();
        let r = if shadow {
            let r = s.provision_shadow_region("gone", 4).unwrap();
            at(Step::ReleaseCommitted, poison);
            r.release()
        } else {
            let r = s.provision_page_region("gone", 1 << 16).unwrap();
            at(Step::ReleaseCommitted, poison);
            r.release()
        };
        assert!(!never_ran(), "{what}");
        let e = r.unwrap_err();
        assert!(
            matches!(
                e,
                Error::DurabilityUnknown {
                    op: Op::FlushData,
                    raw: None,
                    ..
                }
            ),
            "{what}: {e:?}"
        );
        assert_eq!(s.poisoned(), Some(FirstCause::new(None, None)), "{what}");
        drop(s);
        let s = Store::open_readonly(p, Path::new(DIR), opts).unwrap();
        assert!(s.regions().is_empty(), "{what}");
        assert!(
            matches!(
                s.page_region("gone").map(|_| ()),
                Err(Error::NotFound { .. })
            ),
            "{what}"
        );
    }
}

/// A recycle that closes the gate once a range is admitted takes nothing
/// from the range: it is what was durable, not empty.
#[test]
fn test_a_stream_s_range_is_what_was_durable_when_it_was_admitted() {
    let p = SimPlatform::new(SimConfig::volatile(9302));
    let s = Store::create(p, Path::new(DIR), StoreOptions::default()).unwrap();
    let wal = s.provision_append_region("wal", 1 << 20).unwrap();
    let t = wal.append(&[7u8; 8192]).unwrap();
    let _receipt = wal.sync_through(&t).unwrap();
    let other = s.append_region("wal").unwrap();
    at(Step::StreamRange, move || {
        let _fresh = other.recycle().unwrap();
    });
    let range = wal.stream_range(0..1 << 20).unwrap();
    assert!(!never_ran());
    assert_eq!(wal.durable_through(), None);
    let shown = format!("{range:?}");
    assert!(shown.contains("want: 0..8192"), "{shown}");
}
