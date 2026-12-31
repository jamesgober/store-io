//! Every public call that answers "durable", on a drive whose backup fails
//! (DUR-04): the failure becomes known before each step the call takes, and
//! the call never answers "durable" after it. The calls are a table, held
//! against the list of all public ones (`dev/api.txt`): a call that is in
//! neither [`ROWS`] nor [`OTHERS`] fails the test.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    unused_must_use,
    unused_results
)]

mod format2_util;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use format2_util::craft::{region, tear_newer_copy_of, write_regions};
use format2_util::{PAGES, TABLE, count_steps, create, open, opts, tear_what_changes};
use store_io_core::class::Reason;
use store_io_core::error::{Error, NotWrittenCause, OsError, OsErrorSource};
use store_io_engine::completion::Done;
use store_io_engine::{
    AppendRegion, CopyOptions, Directory, DirectoryOptions, DurableReceipt, FileSinkOptions,
    FileSourceOptions, ImportOptions, PageRegion, RegionOptions, ShadowOptions, Store, StoreSet,
    StoreSinkOptions, Submitter, SubmitterConfig, SwapOptions, VerifyOptions, WriteMode,
    copy_store, file_sink, file_source, import, store_sink, swap_into, verify_copy,
};
use store_io_format::meta::RegionKind;
use store_io_platform::{IoBuf, Platform};
use store_io_sim::{SimConfig, SimPlatform};

const B: usize = 4096;
const MIB: u64 = 1 << 20;
/// Past the time the last good look counts.
const STALE: u64 = 60_000;
/// Where another store goes, and an export's files.
const NEW: &str = "/new";
const OUT: &str = "/out";

/// A store or a directory made for one case, with what its call needs.
struct Made {
    p: SimPlatform,
    s: Option<Store<SimPlatform>>,
    d: Option<Directory<SimPlatform>>,
    /// Of a page write in the store.
    receipt: Option<DurableReceipt>,
}

impl Made {
    fn s(&self) -> &Store<SimPlatform> {
        self.s.as_ref().unwrap()
    }
    fn d(&self) -> &Directory<SimPlatform> {
        self.d.as_ref().unwrap()
    }
    fn log(&self) -> AppendRegion<SimPlatform> {
        self.s().append_region("log").unwrap()
    }
    fn pages(&self) -> PageRegion<SimPlatform> {
        self.s().page_region("pages").unwrap()
    }
    fn set(&self) -> StoreSet<SimPlatform> {
        StoreSet::new([self.s().clone()]).unwrap()
    }
    fn dep(&self) -> [DurableReceipt; 1] {
        [self.receipt.unwrap()]
    }
    /// A submitter's operation, taken to its completion.
    fn submitted(
        &self,
        go: impl FnOnce(&mut Submitter<SimPlatform>, IoBuf) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut sub = self.s().submitter(SubmitterConfig::default())?;
        let mut buf = sub.take_buf(B)?;
        buf.as_mut_slice().fill(3);
        go(&mut sub, buf)?;
        let c = sub.wait(1)?.next().unwrap();
        match c.outcome? {
            Done::Written(w) => assert!(w.receipt.is_some(), "{w:?}"),
            Done::Synced(_) | Done::Flushed => {}
            other => panic!("{other:?}"),
        }
        Ok(())
    }
}

/// Who learns of the failure.
#[derive(Clone, Copy, PartialEq)]
enum Learns {
    /// The store the call is made on: a look has come back.
    Store,
    /// Nobody yet: the last good answer is too old, and the call has to ask
    /// before it answers.
    Call,
    /// Nobody yet, and the last good answer is a moment old.
    Late,
}

struct Row {
    /// The public calls it stands for: one, or several that are one path.
    names: &'static [&'static str],
    made: fn() -> Made,
    call: fn(&Made) -> Result<(), Error>,
    learns: Learns,
    /// How many of its last steps come after everything it answers for is
    /// down, and what they do.
    after: (usize, &'static str),
}

const fn row(
    names: &'static [&'static str],
    made: fn() -> Made,
    call: fn(&Made) -> Result<(), Error>,
) -> Row {
    Row {
        names,
        made,
        call,
        learns: Learns::Store,
        after: (0, ""),
    }
}

const fn asks(mut r: Row) -> Row {
    r.learns = Learns::Call;
    r
}

const fn after(mut r: Row, steps: usize, what: &'static str) -> Row {
    r.after = (steps, what);
    r
}

fn sim() -> SimPlatform {
    SimPlatform::new(SimConfig::power_safe(43))
}

fn on(p: SimPlatform, s: Store<SimPlatform>) -> Made {
    Made {
        p,
        s: Some(s),
        d: None,
        receipt: None,
    }
}

/// A region of every kind but the shadow one, which an export refuses, each
/// with something in it.
fn flat() -> Made {
    let p = sim();
    let s = create(&p);
    s.provision_append_region("log", MIB)
        .unwrap()
        .append_durable(&[1; B])
        .unwrap();
    let pages = s.provision_page_region("pages", MIB).unwrap();
    let receipt = pages.write_durable(pages.pos(0).unwrap(), &[1; B]).unwrap();
    s.provision_slot("slot").unwrap().commit(b"one").unwrap();
    Made {
        receipt: Some(receipt),
        ..on(p, s)
    }
}

/// [`flat`], and a shadow region.
fn full() -> Made {
    let m = flat();
    let tree = m.s().provision_shadow_region("tree", 16).unwrap();
    tree.begin().unwrap().commit(b"one").unwrap();
    m
}

/// [`full`], the newest header that `change` writes torn, opened again.
fn older(change: fn(&Store<SimPlatform>)) -> Made {
    let Made { p, s, .. } = full();
    let s = s.unwrap();
    tear_what_changes(&p, format2_util::DIR, &s, change);
    drop(s);
    let s = open(&p);
    on(p, s)
}

fn older_log() -> Made {
    older(|s| drop(s.append_region("log").unwrap().recycle().unwrap()))
}

fn older_pages() -> Made {
    older(|s| drop(s.page_region("pages").unwrap().recycle().unwrap()))
}

fn older_tree() -> Made {
    older(|s| {
        let tree = s.shadow_region("tree").unwrap();
        tree.begin().unwrap().commit(b"two").unwrap();
    })
}

/// A table page whose newest copy is torn.
fn stale_page() -> Made {
    let Made { p, s, .. } = full();
    drop(s);
    tear_newer_copy_of(&p, 0);
    let s = open(&p);
    assert!(s.frozen());
    on(p, s)
}

/// A region without a header.
fn unavailable() -> Made {
    let p = sim();
    drop(create(&p));
    let base = 2 * B as u64 + 2 * u64::from(PAGES) * TABLE;
    let mut broken = region(0, RegionKind::Page, "broken", base, 16 * B as u64);
    broken.write_header = false;
    write_regions(&p, 0, &[broken]);
    let s = open(&p);
    assert_eq!(s.unavailable_regions().len(), 1);
    on(p, s)
}

/// [`full`], its blocks shared with a clone made while it is open.
fn cloned() -> Made {
    use store_io_platform::{FileMode, FileName};
    let p = sim();
    p.with_world(|w| w.set_shared_blocks(true));
    let s = create(&p);
    let dir = p.open_dir(Path::new(format2_util::DIR), false).unwrap();
    let name = FileName::new(store_io_engine::CONTAINER).unwrap();
    let from = p.open_file(&dir, &name, FileMode::ReadOnly).unwrap();
    let len = p.size(&from).unwrap();
    let to = p
        .create_file(&dir, &FileName::new("clone").unwrap())
        .unwrap();
    p.allocate(&to, len).unwrap();
    p.clone_range(&from, 0, &to, 0, len).unwrap().unwrap();
    on(p, s)
}

/// [`flat`], closed, and exported into files.
fn exported() -> Made {
    let Made { p, s, .. } = flat();
    let s = s.unwrap();
    drop(p.open_dir(Path::new(OUT), true).unwrap());
    let mut to = file_sink(p.clone(), Path::new(OUT), FileSinkOptions::default()).unwrap();
    assert!(s.export(&mut to).unwrap().complete);
    drop((to, s));
    Made {
        p,
        s: None,
        d: None,
        receipt: None,
    }
}

fn closed() -> Made {
    let Made { p, s, .. } = full();
    drop(s);
    Made {
        p,
        s: None,
        d: None,
        receipt: None,
    }
}

/// [`closed`], with a copy in [`NEW`].
fn copied() -> Made {
    let m = closed();
    let o = CopyOptions::default().with_store(opts());
    copy_store(m.p.clone(), Path::new(format2_util::DIR), Path::new(NEW), o).unwrap();
    m
}

fn directory() -> Made {
    let p = sim();
    p.with_world(|w| {
        w.set_renames_by_name(false);
        w.set_refusals_known(true);
    });
    let mut o = DirectoryOptions::default();
    o.create = true;
    let d = Directory::open(p.clone(), Path::new("/d"), &o).unwrap();
    d.replace_batch(&[("a", b"1"), ("b", b"1")]).unwrap();
    Made {
        p,
        s: None,
        d: Some(d),
        receipt: None,
    }
}

/// The second rename from here on meets a name that is held.
fn directory_with_a_busy_name() -> Made {
    let m = directory();
    m.p.with_world(|w| {
        let second = w.replace_renames() + 2;
        let busy = OsError {
            code: 303,
            source: OsErrorSource::Win32,
        };
        w.set_fail_rename(Some((second, busy)));
    });
    m
}

const CLOSED: &str = "the space given back, or the copy put in place, after the last word";

static ROWS: &[Row] = &[
    row(&["AppendRegion::append_durable"], full, |m| {
        m.log().append_durable(&[2; B]).map(drop)
    }),
    row(&["AppendRegion::sync_through"], full, |m| {
        let log = m.log();
        log.sync_through(&log.append(&[2; B])?).map(drop)
    }),
    row(&["AppendBatch::commit"], full, |m| {
        let log = m.log();
        let mut b = log.batch();
        b.append(&[2; B])?;
        b.append(&[3; 100])?;
        b.commit().map(drop)
    }),
    row(&["PageRegion::write_durable"], full, |m| {
        let pages = m.pages();
        pages.write_durable(pages.pos(0)?, &[2; B]).map(drop)
    }),
    row(&["PageRegion::sync_through"], full, |m| {
        let pages = m.pages();
        let t = pages.write(pages.pos(0)?, &[2; B])?;
        pages.sync_through(&t).map(drop)
    }),
    row(&["PageBatch::commit"], full, |m| {
        let pages = m.pages();
        let mut b = pages.batch();
        b.write(pages.pos(0)?, &[2; B])?;
        b.write(pages.pos(4 * B as u64)?, &[2; B])?;
        b.commit().map(drop)
    }),
    row(&["CombiningRegion::sync_through"], full, |m| {
        let c = m.log().combining()?;
        let p = c.append(&[2; 100])?;
        c.sync_through(&p).map(drop)
    }),
    row(&["Slot::commit"], full, |m| {
        m.s().slot("slot")?.commit(b"two").map(drop)
    }),
    row(
        &["ShadowTransaction::commit", "ShadowTransaction::commit_at"],
        full,
        |m| {
            let mut t = m.s().shadow_region("tree")?.begin()?;
            t.write(3, &[2; B])?;
            t.commit(b"two").map(drop)
        },
    ),
    row(&["StoreSet::barrier"], full, |m| {
        let t = m.log().append(&[2; B])?;
        m.set().barrier(&[&t]).map(drop)
    }),
    row(&["StoreSet::barrier_each"], full, |m| {
        let t = m.log().append(&[2; B])?;
        m.set().barrier_each(&[&t])?.all().map(drop)
    }),
    row(&["Submitter::append"], full, |m| {
        m.submitted(|sub, buf| {
            sub.append(&m.log(), buf, WriteMode::Durable, 1)
                .map(drop)
                .map_err(|r| r.error)
        })
    }),
    row(&["Submitter::write"], full, |m| {
        let pages = m.pages();
        let at = pages.pos(0)?;
        m.submitted(|sub, buf| {
            sub.write(&pages, at, buf, WriteMode::Durable, 1)
                .map_err(|r| r.error)
        })
    }),
    row(
        &["Submitter::append_after", "StoreSet::submit_append_after"],
        full,
        |m| {
            m.submitted(|sub, buf| {
                m.set()
                    .submit_append_after(sub, &m.log(), &m.dep(), buf, WriteMode::Durable, 1)
                    .map(drop)
                    .map_err(|r| r.error)
            })
        },
    ),
    row(
        &["Submitter::write_after", "StoreSet::submit_write_after"],
        full,
        |m| {
            let pages = m.pages();
            let at = pages.pos(0)?;
            m.submitted(|sub, buf| {
                m.set()
                    .submit_write_after(sub, &pages, &m.dep(), at, buf, WriteMode::Durable, 1)
                    .map(drop)
                    .map_err(|r| r.error)
            })
        },
    ),
    row(&["Submitter::barrier"], full, |m| {
        let t = m.log().append(&[2; B])?;
        m.submitted(|sub, _buf| sub.barrier(&t, 1).map_err(|r| r.error))
    }),
    row(&["Submitter::barrier_all"], full, |m| {
        let _t = m.log().append(&[2; B])?;
        m.submitted(|sub, _buf| sub.barrier_all(1).map_err(|r| r.error))
    }),
    row(
        &[
            "Store::provision_append_region",
            "Store::provision_append_region_default",
            "Store::provision_append_region_with",
        ],
        full,
        |m| {
            let o = RegionOptions::default().with_size(MIB);
            m.s().provision_append_region_with("new", o).map(drop)
        },
    ),
    row(
        &[
            "Store::provision_page_region",
            "Store::provision_page_region_default",
            "Store::provision_page_region_with",
        ],
        full,
        |m| m.s().provision_page_region("new", MIB).map(drop),
    ),
    row(
        &[
            "Store::provision_shadow_region",
            "Store::provision_shadow_region_with",
        ],
        full,
        |m| {
            let o = ShadowOptions::new(16);
            m.s().provision_shadow_region_with("new", o).map(drop)
        },
    ),
    row(&["Store::provision_slot"], full, |m| {
        m.s().provision_slot("new").map(drop)
    }),
    row(
        &[
            "Reservation::provision_append_region",
            "Reservation::provision_append_region_default",
            "Reservation::provision_append_region_with",
        ],
        full,
        |m| {
            let mut r = m.s().reserve_for(0, 2 * MIB)?;
            r.provision_append_region("new", MIB).map(drop)
        },
    ),
    row(
        &[
            "Reservation::provision_page_region",
            "Reservation::provision_page_region_default",
            "Reservation::provision_page_region_with",
        ],
        full,
        |m| {
            let mut r = m.s().reserve_for(0, 2 * MIB)?;
            r.provision_page_region("new", MIB).map(drop)
        },
    ),
    row(&["Reservation::provision_slot"], full, |m| {
        m.s().reserve_for(0, MIB)?.provision_slot("new").map(drop)
    }),
    row(&["AppendRegion::grow"], full, |m| {
        m.log().grow(2 * MIB).map(drop)
    }),
    row(&["PageRegion::grow"], full, |m| {
        m.pages().grow(2 * MIB).map(drop)
    }),
    row(&["AppendRegion::recycle"], full, |m| {
        m.log().recycle().map(drop)
    }),
    row(&["PageRegion::recycle"], full, |m| {
        m.pages().recycle().map(drop)
    }),
    after(
        row(&["AppendRegion::release"], full, |m| m.log().release()),
        1,
        CLOSED,
    ),
    after(
        row(&["PageRegion::release"], full, |m| m.pages().release()),
        1,
        CLOSED,
    ),
    after(
        row(&["ShadowRegion::release"], full, |m| {
            m.s().shadow_region("tree")?.release()
        }),
        1,
        CLOSED,
    ),
    row(&["Store::release_unavailable"], unavailable, |m| {
        let id = m.s().unavailable_regions()[0].id;
        m.s().release_unavailable(id)
    }),
    row(&["AppendRegion::accept_older"], older_log, |m| {
        m.log().accept_older()
    }),
    row(&["PageRegion::accept_older"], older_pages, |m| {
        m.pages().accept_older()
    }),
    row(&["ShadowRegion::accept_rollback"], older_tree, |m| {
        m.s().shadow_region("tree")?.accept_rollback().map(drop)
    }),
    after(
        row(&["Store::accept_page_rollback"], stale_page, |m| {
            m.s().accept_page_rollback(&[0])
        }),
        2,
        "both copies of the page read back",
    ),
    row(&["Store::unshare"], cloned, |m| m.s().unshare().map(drop)),
    asks(row(&["Directory::replace"], directory, |m| {
        m.d().replace("a", b"2").map(drop)
    })),
    asks(row(&["Directory::replace_batch"], directory, |m| {
        m.d()
            .replace_batch(&[("a", b"2"), ("b", b"2")])
            .map(drop)
            .map_err(Error::from)
    })),
    // Stopped partway: `PartlyApplied` says "durable" of what it made.
    asks(row(
        &["Directory::replace_batch"],
        directory_with_a_busy_name,
        |m| {
            m.d()
                .replace_batch(&[("a", b"2"), ("b", b"2")])
                .map(drop)
                .map_err(Error::from)
        },
    )),
    asks(row(&["Directory::remove"], directory, |m| {
        m.d().remove("a").map(drop)
    })),
    asks(row(&["Directory::sync"], directory, |m| {
        m.d().sync().map(drop)
    })),
    after(
        asks(row(&["copy_store"], closed, |m| {
            let o = CopyOptions::default().with_store(opts());
            let from = Path::new(format2_util::DIR);
            copy_store(m.p.clone(), from, Path::new(NEW), o).map(drop)
        })),
        14,
        ASKED_ONCE,
    ),
    after(
        asks(row(&["import"], exported, |m| {
            let o = FileSourceOptions::default();
            let mut from = file_source(m.p.clone(), Path::new(OUT), o)?;
            let mut o = ImportOptions::default();
            o.store = opts();
            import(m.p.clone(), Path::new(NEW), &mut from, o)
                .map(drop)
                .map_err(|e| e.error)
        })),
        8,
        ASKED_ONCE,
    ),
    after(
        asks(row(
            &[
                "store_sink",
                "Store::export",
                "Store::export_with",
                "ExportSink::finish",
            ],
            flat,
            |m| {
                let o = StoreSinkOptions::default().with_store(opts());
                let mut to = store_sink(m.p.clone(), Path::new(NEW), o)?;
                m.s().export(&mut to).map(drop).map_err(|e| e.error)
            },
        )),
        8,
        ASKED_ONCE,
    ),
    after(
        asks(row(&["swap_into"], copied, |m| {
            let (copy, store) = (Path::new(NEW), Path::new(format2_util::DIR));
            swap_into(m.p.clone(), copy, store, SwapOptions::default()).map(drop)
        })),
        7,
        ASKED_ONCE,
    ),
    after(
        asks(row(&["verify_copy"], copied, |m| {
            let (copy, store) = (Path::new(NEW), Path::new(format2_util::DIR));
            let c = verify_copy(m.p.clone(), store, copy, VerifyOptions::default())?;
            assert!(c.is_complete(), "{c:?}");
            Ok(())
        })),
        5,
        ASKED_ONCE,
    ),
];

/// The drive is asked once: by a copy, an import and an export into a store
/// when all the data is down, before the new store is closed and put in
/// place, by a swap and a check before their first change. A call that has
/// begun to change names goes through with it; the data was flushed before
/// that, whatever the drive says.
const ASKED_ONCE: &str = "the changes themselves, after the one question";

/// Every other public call that can fail, and why it is not in the table.
static OTHERS: &[(&str, &[&str])] = &[
    (
        "gives a ticket, which is no receipt",
        &[
            "AppendBatch::write",
            "AppendRegion::append",
            "AppendRegion::append_after",
            "CombiningRegion::append",
            "CombiningRegion::flush_through",
            "PageRegion::write",
            "PageRegion::write_after",
            "StoreSet::append_after",
            "StoreSet::ditto",
            "StoreSet::ditto_pages",
            "StoreSet::write_after",
        ],
    ),
    (
        "writes nothing: prepared in memory",
        &[
            "AppendBatch::append",
            "AppendBatch::append_with",
            "AppendRegion::combining",
            "PageBatch::write",
            "PageBatch::write_with",
            "PageRegion::pos",
            "ShadowRegion::begin",
            "ShadowTransaction::write",
            "Store::submitter",
            "StoreSet::new",
            "Submitter::take_buf",
            "file_sink",
            "file_source",
        ],
    ),
    (
        "reads",
        &[
            "AppendRegion::read",
            "AppendRegion::read_stream",
            "AppendRegion::read_stream_with",
            "AppendRegion::recover",
            "AppendRegion::resume_at",
            "AppendRegion::scan",
            "AppendRegion::scan_with",
            "AppendRegion::stream_range",
            "CombiningRegion::read",
            "Directory::read",
            "PageRegion::read",
            "PageRegion::read_stream",
            "PageRegion::read_stream_with",
            "PageRegion::scan",
            "PageRegion::scan_with",
            "PageRegion::stream_range",
            "ReadStream::cancel",
            "ShadowRegion::snapshot",
            "ShadowSnapshot::read",
            "ShadowTransaction::read",
            "Slot::read",
            "Store::append_region",
            "Store::open_readonly",
            "Store::open_readonly_with",
            "Store::page_region",
            "Store::prefetch",
            "Store::shadow_region",
            "Store::slot",
            "Submitter::read_append",
            "Submitter::read_page",
            "probe",
        ],
    ),
    (
        "hands on what other calls answered",
        &["Each::all", "Each::into_vec", "Submitter::wait"],
    ),
    (
        "a value's own bytes or limits",
        &[
            "ExportHeader::from_bytes",
            "ExportHeader::to_bytes",
            "RegionInfo::from_bytes",
            "RegionInfo::to_bytes",
            "RegionInfo::validate",
            "RegionOptions::validate",
        ],
    ),
    (
        "one side of an export or import, whose own call answers",
        &[
            "ExportSink::begin",
            "ExportSink::data",
            "ExportSink::end_region",
            "ExportSink::region",
            "ExportSink::settle",
            "ImportSource::header",
            "ImportSource::next_region",
            "ImportSource::read",
        ],
    ),
    (
        "takes room, which holds nothing yet",
        &["Store::reserve_for"],
    ),
    (
        "reads the drive itself as it starts, and refuses one that failed",
        &[
            "Directory::open",
            "Directory::open_with",
            "Store::create",
            "Store::open",
            "Store::open_with",
        ],
    ),
];

/// The table holds every public call that can fail, each once, and none
/// that is gone.
#[test]
fn test_no_public_call_is_missing_from_the_table() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let list = root.join("dev/api.txt");
    if !root.join("crates").is_dir() {
        // The published crate, outside the repository.
        return;
    }
    let list = std::fs::read_to_string(list).unwrap();
    let public: BTreeSet<&str> = list
        .lines()
        .filter(|l| l.contains("Result<"))
        .filter_map(|l| {
            let (_, call) = l.split_once("fn store_io::")?;
            Some(call.split(['(', '<']).next().unwrap())
        })
        .collect();
    assert!(public.len() > 100, "{} calls: not the list", public.len());
    let rows: BTreeSet<&str> = ROWS.iter().flat_map(|r| r.names).copied().collect();
    let others: Vec<&str> = OTHERS.iter().flat_map(|(_, n)| *n).copied().collect();
    let set: BTreeSet<&str> = others.iter().copied().collect();
    assert_eq!(set.len(), others.len(), "one of the others is there twice");
    let both: Vec<_> = rows.intersection(&set).collect();
    assert!(both.is_empty(), "in the table and beside it: {both:?}");
    let known: BTreeSet<&str> = rows.union(&set).copied().collect();
    let missing: Vec<_> = public.difference(&known).collect();
    assert!(
        missing.is_empty(),
        "public, and nobody says whether they answer \"durable\": {missing:?}"
    );
    let gone: Vec<_> = known.difference(&public).collect();
    assert!(gone.is_empty(), "no longer public: {gone:?}");
}

/// The failure, with the next write, learned as `learns` says.
fn fail(m: &Made, learns: Learns) {
    m.p.with_world(|w| {
        let now = w.writes();
        w.drive_health(0).backup_fails = Some(now);
    });
    match learns {
        Learns::Store => m.s().look_alone(),
        Learns::Call => m.p.with_world(|w| w.advance_clock(STALE)),
        Learns::Late => {}
    }
}

/// `call` with the failure before its step `at`, from 1.
fn failed_before(row: &Row, at: usize, learns: Learns) -> Result<(), Error> {
    let m = Arc::new((row.made)());
    let (steps, seen) = (AtomicUsize::new(0), Arc::downgrade(&m));
    m.p.with_world(|w| {
        w.set_step_probe(Some(Arc::new(move || {
            if steps.fetch_add(1, Ordering::Relaxed) + 1 == at {
                fail(&seen.upgrade().unwrap(), learns);
            }
            false
        })));
    });
    let r = (row.call)(&m);
    m.p.with_world(|w| w.set_step_probe(None));
    r
}

/// Whether the answer says that something is durable.
fn says_durable(r: &Result<(), Error>) -> bool {
    matches!(r, Ok(()) | Err(Error::PartlyApplied { .. }))
}

#[test]
fn test_no_call_answers_durable_once_the_backup_is_known_to_have_failed() {
    let mut wrong = Vec::new();
    for row in ROWS {
        let name = row.names[0];
        let m = (row.made)();
        let (r, steps) = count_steps(&m.p, || (row.call)(&m));
        assert!(says_durable(&r), "{name} on a good drive: {r:?}");
        assert!(steps > row.after.0, "{name}: {steps} steps");
        drop(m);

        // Known before the call.
        let m = (row.made)();
        fail(&m, row.learns);
        let mut answers = vec![(0, (row.call)(&m))];
        drop(m);
        answers.extend((1..=steps).map(|at| (at, failed_before(row, at, row.learns))));
        for (at, r) in answers {
            let late = at > steps - row.after.0;
            let right = match &r {
                r if says_durable(r) => late,
                // A new store there, or a call that opens none: refused as an
                // open is.
                Err(Error::UnsafeDevice { reasons, .. } | Error::Unverified { reasons, .. }) => {
                    reasons.contains(Reason::BackupFailed)
                }
                Err(Error::Poisoned { first }) => first.reason == Some(Reason::BackupFailed),
                Err(Error::DurabilityUnknown { ctx, .. }) => {
                    ctx.reason() == Some(Reason::BackupFailed)
                }
                _ => false,
            };
            if !right {
                wrong.push(format!("{name}, step {at} of {steps}: {r:?}"));
            }
        }
        if row.after.0 > 0 {
            eprintln!(
                "{name}: {} steps after its word: {}",
                row.after.0, row.after.1
            );
        }
    }
    assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
}

/// A call that makes a store, or says that one is whole, asks the drive
/// itself: after its `Ok` somebody may delete the original, so an answer of
/// a moment ago is not enough.
#[test]
fn test_no_new_store_rests_on_an_answer_from_before_it_was_written() {
    let mut calls = 0;
    for row in ROWS.iter().filter(|r| r.after.1 == ASKED_ONCE) {
        calls += 1;
        let m = (row.made)();
        let (r, steps) = count_steps(&m.p, || (row.call)(&m));
        r.unwrap();
        for at in 1..=steps - row.after.0 {
            let r = failed_before(row, at, Learns::Late);
            assert!(!says_durable(&r), "{}, step {at} of {steps}", row.names[0]);
        }
    }
    assert_eq!(calls, 5);
}

/// The name that is held stops the batch, on a good drive.
#[test]
fn test_the_batch_that_stops_partway_is_one() {
    let m = directory_with_a_busy_name();
    let r = m.d().replace_batch(&[("a", b"2"), ("b", b"2")]);
    let e = Error::partly_applied(1, NotWrittenCause::NameBusy);
    assert_eq!(r.map(drop).map_err(Error::from), Err(e));
}
