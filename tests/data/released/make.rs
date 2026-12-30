//! Makes the files of `tests/data/released/<version>/`, run against that
//! version's own release (see `tests/data/released/README.md`). Features
//! name what the release can write: `f2` container format 2, `shadow`
//! shadow regions and the source stamp, `export` the export record,
//! `older` the marks of a region that may be older.

use std::path::Path;

use store_io::{Store, StoreOptions};

const B: usize = 4096;

/// Block `i` of the region with number `salt`.
fn block(salt: u8, i: u64) -> Vec<u8> {
    (0..B as u64)
        .map(|j| salt ^ (i.wrapping_mul(31) ^ j.wrapping_mul(7)) as u8)
        .collect()
}

fn record(tag: &str, i: u32) -> Vec<u8> {
    format!("{tag} record {i:04}").into_bytes()
}

fn options(keyed: bool) -> StoreOptions {
    // By field: the setters came with 0.7.
    let mut o = StoreOptions::default();
    o.trust.override_refusal = true;
    o.block_size = Some(B as u32);
    o.log2_table_slot = 12;
    o.keyed_fill = keyed;
    #[cfg(feature = "f2")]
    {
        o.region_capacity = 1;
    }
    o
}

/// Pages, a log on its second generation, a slot written twice, a slot
/// never written, a region released; in format 2 also one grown within its
/// cap and one grown past its first extent.
fn fill(s: &Store) {
    let pages = s.provision_page_region("pages", 8 * B as u64).unwrap();
    for i in 0..6 {
        let _ = pages
            .write_durable(pages.pos(i * B as u64).unwrap(), &block(1, i))
            .unwrap();
    }
    let gone = s.provision_page_region("gone", 4 * B as u64).unwrap();
    let _ = gone
        .write_durable(gone.pos(0).unwrap(), &block(2, 0))
        .unwrap();
    let log = s.provision_append_region("log", 16 * B as u64).unwrap();
    for i in 0..3 {
        let _ = log.append_durable(&record("lost", i)).unwrap();
    }
    let log = log.recycle().unwrap();
    for i in 0..10 {
        let _ = log.append_durable(&record("log", i)).unwrap();
    }
    let slot = s.provision_slot("manifest").unwrap();
    let _ = slot.commit(b"manifest v1").unwrap();
    let _ = slot.commit(b"manifest v2").unwrap();
    let _ = s.provision_slot("unused").unwrap();
    #[cfg(feature = "f2")]
    {
        use store_io::RegionOptions;
        let (size, most) = (2 * B as u64, 8 * B as u64);
        #[cfg(not(feature = "export"))]
        let o = RegionOptions::default().size(size).max_size(most);
        #[cfg(feature = "export")]
        let o = RegionOptions::default().with_size(size).with_max_size(most);
        let capped = s.provision_page_region_with("capped", o).unwrap();
        let _ = capped.grow(6 * B as u64).unwrap();
        let _ = capped
            .write_durable(capped.pos(5 * B as u64).unwrap(), &block(3, 5))
            .unwrap();
        let grown = s.provision_page_region("grown", 2 * B as u64).unwrap();
        let _ = grown.grow(12 * B as u64).unwrap();
        let _ = grown
            .write_durable(grown.pos(11 * B as u64).unwrap(), &block(4, 11))
            .unwrap();
    }
    gone.release().unwrap();
}

#[cfg(feature = "shadow")]
fn tree(s: &Store) {
    let t = s.provision_shadow_region("tree", 8).unwrap();
    for v in 0..3u8 {
        let mut x = t.begin().unwrap();
        x.write(u32::from(v), &block(5, u64::from(v))).unwrap();
        x.write(7, &block(6, u64::from(v))).unwrap();
        let _ = x.commit_at(&[b'r', v], 100 + u64::from(v)).unwrap();
    }
}

fn main() {
    let out = std::env::args().nth(1).unwrap();
    let out = Path::new(&out);
    let at = |n: &str| out.join(n);

    // Closed cleanly, opened again for one write, closed again.
    fill(&Store::create(at("closed"), options(false)).unwrap());
    let s = Store::open_with(at("closed"), options(false)).unwrap();
    let pages = s.page_region("pages").unwrap();
    let _ = pages
        .write_durable(pages.pos(6 * B as u64).unwrap(), &block(1, 6))
        .unwrap();
    drop((pages, s));

    #[cfg(feature = "shadow")]
    {
        let mut o = store_io::CopyOptions::default();
        o.store = options(false);
        let _ = store_io::copy_store(at("closed"), at("copy"), o).unwrap();
    }
    #[cfg(feature = "export")]
    {
        let s = Store::open_readonly(at("closed")).unwrap();
        std::fs::create_dir(at("export")).unwrap();
        let mut sink =
            store_io::file_sink(at("export"), store_io::FileSinkOptions::default()).unwrap();
        let _ = s.export(&mut sink).unwrap();
    }
    #[cfg(feature = "older")]
    older(out);

    // Never closed: the process ends with the store open.
    let s = Store::create(at("cut"), options(true)).unwrap();
    fill(&s);
    #[cfg(feature = "shadow")]
    tree(&s);
    std::process::abort();
}

/// A region whose newest header was damaged: `settled` was accepted as it
/// is, `doubt` was copied without settling it.
#[cfg(feature = "older")]
fn older(out: &Path) {
    use std::os::unix::fs::FileExt;
    let damaged = out.join("damaged");
    let s = Store::create(&damaged, options(false)).unwrap();
    for name in ["settled", "doubt"] {
        let r = s.provision_page_region(name, 4 * B as u64).unwrap();
        let r = r.recycle().unwrap();
        let _ = r.write_durable(r.pos(0).unwrap(), &block(7, 0)).unwrap();
        let _ = r.recycle().unwrap();
    }
    drop(s);
    // Each region's newest header slot (generation 3) made unreadable.
    let f = std::fs::File::options()
        .read(true)
        .write(true)
        .open(damaged.join("store.sio"))
        .unwrap();
    let len = f.metadata().unwrap().len();
    let mut hit = 0;
    for at in (0..len).step_by(B) {
        let mut h = [0u8; 128];
        f.read_exact_at(&mut h, at).unwrap();
        let word = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().unwrap());
        if &h[..8] == b"SIOSLOT\0" && word(48) >> 62 == 1 && word(56) == 3 {
            f.write_all_at(&[0xEE; 64], at + 64).unwrap();
            hit += 1;
        }
    }
    assert_eq!(hit, 2);
    f.sync_all().unwrap();
    drop(f);
    let s = Store::open_with(&damaged, options(false)).unwrap();
    let r = s.page_region("settled").unwrap();
    assert!(r.may_be_older() && s.page_region("doubt").unwrap().may_be_older());
    r.accept_older().unwrap();
    drop((r, s));
    let _ = store_io::copy_store(
        &damaged,
        out.join("older"),
        store_io::CopyOptions::default()
            .with_store(options(false))
            .with_accept_older(true),
    )
    .unwrap();
}
