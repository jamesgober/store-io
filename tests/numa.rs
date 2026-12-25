//! NUMA placement and the memory registrar (R5.11, R5.12) on the real file
//! system under `$STORE_IO_TEST_DIR` (else as tests/native.rs): a store
//! asked to place itself on its device's node opens whatever the machine
//! is (one node, a device that reports none, a platform that cannot
//! place), reports what placement came to consistently with the probe,
//! and its registrar hears every arena once with matching ranges. On a
//! machine of one node (detected: Linux's sysfs, Windows'
//! `GetNumaHighestNodeNumber`) whose device reports node 0, the store
//! binds to that node, which changes nothing (D-205).

#![allow(clippy::unwrap_used, unused_results)]

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use store_io::{HostOptions, NodePlacement, NumaPolicy, Registrar, Store, StoreOptions, Trust};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let base = std::env::var_os("STORE_IO_TEST_DIR")
            .or_else(|| std::env::var_os("HOME").filter(|_| cfg!(target_os = "linux")))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!(
            ".store-io-numa-{}-{}-{tag}",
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

/// Registered ranges not yet unregistered.
#[derive(Default)]
struct Live(Mutex<(Vec<(usize, usize)>, usize)>);

impl Registrar for Live {
    fn register(&self, base: NonNull<u8>, len: usize) {
        let mut g = self.0.lock().unwrap();
        g.0.push((base.as_ptr() as usize, len));
        g.1 += 1;
    }
    fn unregister(&self, base: NonNull<u8>, len: usize) {
        let mut g = self.0.lock().unwrap();
        let at =
            g.0.iter()
                .position(|&r| r == (base.as_ptr() as usize, len))
                .unwrap();
        g.0.swap_remove(at);
    }
}

/// The machine's NUMA nodes, where they can be counted: Linux's
/// `/sys/devices/system/node/node<N>` directories, Windows' highest node
/// number plus one; `None` elsewhere or when they cannot be read.
fn host_nodes() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        let n = std::fs::read_dir("/sys/devices/system/node")
            .ok()?
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name().to_str().is_some_and(|n| {
                    n.strip_prefix("node")
                        .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
                })
            })
            .count();
        (n > 0).then_some(n)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::GetNumaHighestNodeNumber;
        let mut highest = 0u32;
        // SAFETY: writes one u32 through the pointer, valid and exclusively
        // borrowed for the call.
        if unsafe { GetNumaHighestNodeNumber(&mut highest) } == 0 {
            return None;
        }
        usize::try_from(highest).ok().map(|h| h + 1)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}

#[test]
fn test_a_placed_store_opens_and_reports_as_the_probe_reads_its_device() {
    let t = TempDir::new("placed");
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
    let live = Arc::new(Live::default());
    let host = HostOptions::default()
        .numa(NumaPolicy::DeviceNode)
        .registrar(Arc::clone(&live) as Arc<dyn Registrar>);
    let s = Store::create_with_host(&t.0, opts.clone(), host.clone()).unwrap();
    let n = s.report().numa.clone();
    assert_eq!(n.policy, NumaPolicy::DeviceNode);
    assert_eq!(n.node, probe.evidence.device.numa_node);
    match n.node {
        None => {
            assert_eq!(n.arena, NodePlacement::NoNode);
            assert_eq!(n.flush_thread(), NodePlacement::NoNode);
        }
        // One node, the device on it: bound to it (harmless), the pool
        // placed and the flush thread too when the store runs one.
        Some(node) if host_nodes() == Some(1) && cfg!(any(target_os = "linux", windows)) => {
            assert_eq!(node, 0, "a one-node machine's device on another node");
            assert_eq!(n.arena, NodePlacement::Placed { node: 0 }, "{n:?}");
            assert!(
                matches!(
                    n.flush_thread(),
                    NodePlacement::Placed { node: 0 } | NodePlacement::NoThread
                ),
                "{n:?}"
            );
        }
        Some(node) => {
            assert!(
                matches!(
                    n.arena,
                    NodePlacement::Placed { .. }
                        | NodePlacement::Failed { .. }
                        | NodePlacement::Unsupported
                ),
                "{n:?}"
            );
            if cfg!(any(target_os = "linux", windows)) {
                assert_ne!(n.arena, NodePlacement::Unsupported, "{n:?}");
            }
            if let NodePlacement::Placed { node: at } = n.arena {
                assert_eq!(at, node);
            }
        }
    }
    let wal = s.provision_append_region("wal", 1 << 20).unwrap();
    let tk = wal.append(&[3u8; 4096]).unwrap();
    let _receipt = wal.sync_through(&tk).unwrap();
    drop(wal);
    assert!(!live.0.lock().unwrap().0.is_empty());
    drop(s);
    assert!(
        live.0.lock().unwrap().0.is_empty(),
        "every arena unregistered"
    );
    let s = Store::open_with_host(&t.0, opts, host).unwrap();
    let mut out = [0u8; 4096];
    s.append_region("wal").unwrap().read(0, &mut out).unwrap();
    assert_eq!(out, [3u8; 4096]);
    drop(s);
    let g = live.0.lock().unwrap();
    assert!(g.0.is_empty());
    assert!(
        g.1 >= 3,
        "create's pool, open's boot pool and pool: {}",
        g.1
    );
}
