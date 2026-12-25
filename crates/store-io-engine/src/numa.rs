//! NUMA placement and memory registration (PLANNING R5.11, R5.12): what a
//! store is asked beside its [`StoreOptions`](crate::StoreOptions)
//! ([`HostOptions`]), and what it did ([`NumaReport`]).
//!
//! On a machine of several NUMA nodes the bytes a commit moves are copied
//! through the store's pool, so where the pool lives matters: a pool on the
//! device's node keeps its traffic off the link between nodes. Barriers
//! are led by the caller's threads, so callers pin their own threads; the
//! store places its pool and its flush thread. Placement changes speed,
//! never bytes or durability: it is reported, never a reason to fail.

use std::sync::{Arc, OnceLock};

use store_io_buf::{NodeBinding, Placement, Registrar};
use store_io_core::evidence::Evidence;
use store_io_platform::RawResult;

/// Where a store places its memory and its flush thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum NumaPolicy {
    /// Nothing placed (the default): the OS places the pool where the
    /// pages are first touched, and the flush thread runs anywhere.
    #[default]
    Off,
    /// The pool's memory on the NUMA node the device reports
    /// ([`DeviceFacts::numa_node`](store_io_core::evidence::DeviceFacts::numa_node)),
    /// placed before anything touches it (Linux `mbind`, preferring the
    /// node and falling back to another only when it has no free page;
    /// Windows `VirtualAllocExNuma`), and the flush thread restricted to
    /// that node's CPUs. A device that reports no node, or a platform that
    /// cannot place (macOS), is reported and the store opens as without.
    DeviceNode,
}

/// What a store is asked beside its
/// [`StoreOptions`](crate::StoreOptions): NUMA placement and a memory
/// registrar (PLANNING R5.11, R5.12). The default asks for neither, as
/// `create`, `open` and `open_readonly` do.
///
/// Taken by `Store::create_with_host`, `open_with_host` and
/// `open_readonly_with_host`. A separate type in 0.6.x, since
/// `StoreOptions` cannot gain fields without breaking callers that build
/// it field by field; its fields join `StoreOptions` at 0.7.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct HostOptions {
    /// Where the store places its pool and flush thread (default
    /// [`NumaPolicy::Off`]).
    pub numa: NumaPolicy,
    /// Told of every arena the store maps for its buffers (its pool, the
    /// short-lived pool an open reads the metadata with, its direct-write
    /// slots), once each after it is mapped, placed and protected and
    /// before any buffer is used, and again, with the same range, before
    /// it is unmapped: when the last reference to it goes (the store's
    /// last handle and every buffer taken from it, so possibly on a
    /// caller's thread after the store has closed; the metadata pool
    /// before `open` returns), and on every failure path of `create` and
    /// `open`. Must not panic or call back into the store (see
    /// [`Registrar`]). Default none.
    pub registrar: Option<Arc<dyn Registrar>>,
}

impl HostOptions {
    /// Places the store as `policy` says.
    #[must_use]
    pub fn numa(mut self, policy: NumaPolicy) -> Self {
        self.numa = policy;
        self
    }

    /// Tells `registrar` of every arena the store maps.
    #[must_use]
    pub fn registrar(mut self, registrar: Arc<dyn Registrar>) -> Self {
        self.registrar = Some(registrar);
        self
    }

    /// The node asked for: the device's, under [`NumaPolicy::DeviceNode`].
    fn node(&self, ev: &Evidence) -> Option<u16> {
        match self.numa {
            NumaPolicy::DeviceNode => ev.device.numa_node,
            NumaPolicy::Off => None,
        }
    }

    /// The pool placement for a store on `ev`'s device.
    pub(crate) fn placement(&self, ev: &Evidence) -> Placement {
        let mut p = Placement::default();
        if let Some(node) = self.node(ev) {
            p = p.on_node(node);
        }
        if let Some(r) = &self.registrar {
            p = p.with_registrar(Arc::clone(r));
        }
        p
    }
}

impl core::fmt::Debug for HostOptions {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HostOptions")
            .field("numa", &self.numa)
            .field("registrar", &self.registrar.is_some())
            .finish()
    }
}

/// What placing one thing on a NUMA node came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NodePlacement {
    /// [`NumaPolicy::Off`]: nothing asked.
    NotAsked,
    /// The device reports no NUMA node (one-node machines often do not,
    /// nor do virtual disks): nothing placed.
    NoNode,
    /// The store runs no flush thread (read-only, or a device that needs
    /// no flush), or the OS refused to start one.
    NoThread,
    /// The platform cannot place it (macOS; memory under Miri).
    Unsupported,
    /// Placed on the node.
    Placed {
        /// The node.
        node: u16,
    },
    /// The system refused (a node that does not exist or is offline, CPUs
    /// this process may not run on); the store runs as without placement.
    Failed {
        /// The node asked for.
        node: u16,
        /// Raw OS error code (errno or Win32).
        code: i32,
    },
}

impl NodePlacement {
    /// A pool's arena binding as a placement.
    fn of_binding(b: NodeBinding) -> Self {
        match b {
            NodeBinding::Placed(node) => Self::Placed { node },
            NodeBinding::Failed { node, code } => Self::Failed { node, code },
            NodeBinding::NotAsked => Self::NoNode,
            _ => Self::Unsupported,
        }
    }

    /// `Platform::set_thread_node`'s answer for `node` as a placement.
    pub(crate) fn of_thread(node: u16, r: Option<RawResult<()>>) -> Self {
        match r {
            None => Self::Unsupported,
            Some(Ok(())) => Self::Placed { node },
            Some(Err(e)) => Self::Failed { node, code: e.code },
        }
    }
}

/// Where a store placed its pool and flush thread
/// ([`StoreReport::numa`](crate::StoreReport::numa)).
#[derive(Clone)]
#[non_exhaustive]
pub struct NumaReport {
    /// What was asked.
    pub policy: NumaPolicy,
    /// The device's NUMA node as the probe read it (`None`: not reported).
    pub node: Option<u16>,
    /// The store's pool (its arena and its direct-write slots).
    pub arena: NodePlacement,
    /// The flush thread's, set once by the thread itself.
    flush_thread: Arc<OnceLock<NodePlacement>>,
}

impl NumaReport {
    /// The report of a store placed as `host` asks on `ev`'s device, its
    /// pool bound as `arena` says.
    pub(crate) fn new(host: &HostOptions, ev: &Evidence, arena: NodeBinding) -> Self {
        let node = ev.device.numa_node;
        let (arena, thread) = match (host.numa, node) {
            (NumaPolicy::Off, _) => (NodePlacement::NotAsked, Some(NodePlacement::NotAsked)),
            (NumaPolicy::DeviceNode, None) => (NodePlacement::NoNode, Some(NodePlacement::NoNode)),
            (NumaPolicy::DeviceNode, Some(_)) => (NodePlacement::of_binding(arena), None),
        };
        let flush_thread = Arc::new(OnceLock::new());
        if let Some(t) = thread {
            let _first = flush_thread.set(t);
        }
        Self {
            policy: host.numa,
            node,
            arena,
            flush_thread,
        }
    }

    /// The flush thread's placement. A store asked to place starts its
    /// flush thread at create or open, and the thread places itself before
    /// the call returns; [`NodePlacement::NoThread`] for a store that runs
    /// none (a thread started later, on a first flush, places itself and
    /// records it then).
    #[must_use]
    pub fn flush_thread(&self) -> NodePlacement {
        self.flush_thread
            .get()
            .copied()
            .unwrap_or(NodePlacement::NoThread)
    }

    /// The node the flush thread is to be placed on: the device's, when
    /// placement is asked and the thread's placement is not yet decided.
    pub(crate) fn thread_node(&self) -> Option<u16> {
        match self.policy {
            NumaPolicy::DeviceNode if self.flush_thread.get().is_none() => self.node,
            _ => None,
        }
    }

    /// Records the flush thread's placement (the first one recorded stays).
    pub(crate) fn set_flush_thread(&self, p: NodePlacement) {
        let _first = self.flush_thread.set(p);
    }
}

impl core::fmt::Debug for NumaReport {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NumaReport")
            .field("policy", &self.policy)
            .field("node", &self.node)
            .field("arena", &self.arena)
            .field("flush_thread", &self.flush_thread())
            .finish()
    }
}

impl core::fmt::Display for NodePlacement {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NotAsked => f.write_str("not asked"),
            Self::NoNode => f.write_str("device reports no node"),
            Self::NoThread => f.write_str("no flush thread"),
            Self::Unsupported => f.write_str("unsupported here"),
            Self::Placed { node } => write!(f, "node {node}"),
            Self::Failed { node, code } => write!(f, "node {node} refused (OS error {code})"),
        }
    }
}
