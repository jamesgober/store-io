//! Hooks told when an arena is mapped and unmapped (PLANNING R5.12, a
//! cluster hook): a caller that registers memory with a device (an RDMA
//! adapter's memory regions, a GPU's pinned host memory) learns every
//! range the pool's buffers can come from, once, before any buffer is
//! handed out, and is told again, with the same range, before the range is
//! unmapped.

use core::ptr::NonNull;

/// Told when an arena is mapped and before it is unmapped.
///
/// [`Self::register`] is called exactly once per arena, after the arena is
/// mapped, placed on its NUMA node and protected, and before any of its
/// buffers is handed out; [`Self::unregister`] exactly once, with the same
/// `base` and `len`, when the arena is dropped, before its memory is
/// released: when the last reference to it goes (the pool and every buffer
/// taken from it, so possibly after the store that made it has closed),
/// and on every failure path (a store whose open fails after mapping its
/// pool drops it). Both default to doing nothing.
///
/// Where the calls come from: `register` from the thread creating the pool
/// (the one calling `create` or `open`); `unregister` from whichever
/// thread drops the last reference, which may be a caller's own thread
/// dropping an `IoBuf` after the store has closed. No lock of the pool is
/// held during either.
///
/// They cannot fail, and must not panic or call back into the store or
/// the pool:
/// - a registrar that cannot register keeps that fact itself (and its users
///   fall back to their unregistered path);
/// - a panic in `register` fails the pool's creation (the arena is
///   unmapped without `unregister`, since it never registered);
/// - a panic in `unregister` leaks the mapping (it is never unmapped), and
///   aborts the process if the thread is already unwinding;
/// - a call back into the store can deadlock or recurse into the drop.
///
/// Options hold it as an `Arc<dyn Registrar>`, so it owns what it keeps. A
/// method added later has a default.
///
/// The memory stays the pool's: a registrar never reads or writes it, and
/// must not keep using the range after `unregister` returns.
pub trait Registrar: Send + Sync {
    /// `len` bytes at `base` are mapped and will hold buffers.
    fn register(&self, base: NonNull<u8>, len: usize) {
        let _ = (base, len);
    }

    /// The range given to [`Self::register`] is about to be unmapped.
    fn unregister(&self, base: NonNull<u8>, len: usize) {
        let _ = (base, len);
    }
}

/// A registrar prints as its type's role: it need not be `Debug` itself.
impl core::fmt::Debug for dyn Registrar {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Registrar")
    }
}
