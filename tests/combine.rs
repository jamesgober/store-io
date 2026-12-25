//! Write-combining append regions (R5.8) on the real file system under
//! `$STORE_IO_TEST_DIR` (else as tests/native.rs): many small records from
//! several threads through one tail, made durable, read back after a
//! reopen.

#![allow(clippy::unwrap_used, clippy::expect_used, unused_results)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use store_io::{Store, StoreOptions, Trust};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-combine-{}-{}-{tag}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _cleanup = std::fs::remove_dir_all(&self.0);
    }
}

fn record(t: u32, i: u32) -> [u8; 64] {
    let mut r = [0u8; 64];
    r[..4].copy_from_slice(&t.to_le_bytes());
    r[4..8].copy_from_slice(&i.to_le_bytes());
    r[8..].fill((t * 7 + i) as u8 | 1);
    r
}

/// Four threads append 500 records each through clones of one handle; each
/// syncs its last; every record reads back where its `Packed` says, before
/// and after a reopen.
#[test]
fn test_the_native_backend_combines_records_from_many_threads() {
    let t = TempDir::new("threads");
    let probe = store_io::probe(&t.0).unwrap();
    let opts = StoreOptions {
        trust: Trust {
            override_refusal: !matches!(
                probe.decision.durable_open,
                store_io::DurableOpen::Allowed
            ),
            ..Trust::default()
        },
        ..StoreOptions::default()
    };
    let s = Store::create(&t.0, opts.clone()).unwrap();
    let wal = s.provision_append_region("wal", 8 << 20).unwrap();
    let c = wal.combining().unwrap();
    let placed: Vec<Vec<(u64, [u8; 64])>> = std::thread::scope(|scope| {
        let hs: Vec<_> = (0..4u32)
            .map(|th| {
                let c = c.clone();
                scope.spawn(move || {
                    let mut mine = Vec::new();
                    let mut last = None;
                    for i in 0..500 {
                        let r = record(th, i);
                        let p = c.append(&r).unwrap();
                        mine.push((p.offset(), r));
                        last = Some(p);
                    }
                    let _receipt = c.sync_through(&last.unwrap()).unwrap();
                    mine
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    drop(c);
    let check = |wal: &store_io::AppendRegion| {
        for (at, r) in placed.iter().flatten() {
            let start = at / 4096 * 4096;
            let mut b = vec![0u8; (at - start) as usize + 64];
            wal.read(start, &mut b).unwrap();
            assert_eq!(&b[(at - start) as usize..], r, "at {at}");
        }
    };
    check(&wal);
    drop((wal, s));
    let s = Store::open_readonly_with(&t.0, opts).unwrap();
    check(&s.append_region("wal").unwrap());
}
