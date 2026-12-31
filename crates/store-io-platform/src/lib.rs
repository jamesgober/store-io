//! # store-io-platform
//!
//! The boundary between store-io's engine and the operating system.
//!
//! Everything above this crate (error classification, barriers, formats,
//! provisioning, slots) is one shared code path. Below it, each platform
//! backend (Linux, Windows, macOS) and the deterministic simulator implement
//! two traits:
//!
//! - [`Platform`]: metadata operations (open, create, rename, directory
//!   flush, lock, allocate, full flush, probe), synchronous and off the hot
//!   path, plus a factory for per-thread [`Queue`]s.
//! - [`Queue`]: data operations, completion-shaped. [`Queue::submit`] takes
//!   an [`IoOp`] that owns its buffer; the buffer comes back in a
//!   [`Completion`]. A synchronous backend performs the system call inside
//!   `submit` and completes immediately (no thread hop); the simulator and the
//!   io_uring / IOCP backends complete later, possibly out of order.
//!
//! Backends return raw operating-system codes ([`OsError`]) and never
//! classify them; the engine decides what an error means (see
//! `store_io_core::errno`).
//!
//! ## Contracts every implementation keeps
//!
//! 1. An operation's buffer is not touched by the caller between `submit` and
//!    the completion that returns it, and is never freed by the backend: it is
//!    returned in the completion, or in [`Rejected`] if `submit` refuses it.
//!    Only a failed completion may withhold it, for ever, when the kernel may
//!    still use it (an asynchronous backend that lost track of its kernel).
//! 2. A file handle passed in an operation stays open until that operation's
//!    completion has been reaped. The engine guarantees this by keeping the
//!    handle alive while operations are in flight; a backend may copy the raw
//!    descriptor.
//! 3. `submit` returning `Err` means the operation never reached the kernel or
//!    device (the media is untouched).
//! 4. A completion's `result` is the raw outcome: `Ok(n)` bytes transferred,
//!    which may be short, or `Err(code)`.
//! 5. No call ever waits with a timeout. [`Queue::wait`] blocks until the
//!    requested completions exist.
//! 6. A [`Digested`] a queue reports with a completion is its operation's
//!    [`Digest`] applied to exactly the bytes the completion says were
//!    transferred, after the transfer and before the completion is visible
//!    ([`Queue::submit_digested`]). A queue may report none; it never
//!    reports one for a failed operation or a flush. The digest's function
//!    may run on a backend's worker threads, shared by every queue of the
//!    process: it must be cheap and must not panic (a panic there aborts
//!    the process).

#![deny(warnings)]
#![forbid(unsafe_code)]

use core::fmt;
use std::path::Path;

pub use store_io_buf::IoBuf;
pub use store_io_core::error::OsError;
pub use store_io_core::evidence::Evidence;
pub use store_io_core::identity::DeviceIdentity;

/// Result carrying a raw operating-system error.
pub type RawResult<T> = Result<T, OsError>;

/// A single path component: 1 to 255 bytes, no separators, not `.` or `..`,
/// no NUL. Validated once at construction so backends never see a path that
/// could escape its directory.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct FileName(String);

/// The name is not a valid single path component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidFileName;

impl fmt::Display for InvalidFileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a single path component (1-255 bytes, no separators, not . or .., no NUL)")
    }
}

impl std::error::Error for InvalidFileName {}

impl FileName {
    /// Validates a file name.
    ///
    /// # Errors
    ///
    /// [`InvalidFileName`] for an empty, overlong, `.`/`..`, or separator- or
    /// NUL-containing name.
    ///
    /// # Examples
    ///
    /// ```
    /// use store_io_platform::FileName;
    /// assert!(FileName::new("store.sio").is_ok());
    /// assert!(FileName::new("../etc").is_err());
    /// assert!(FileName::new("a/b").is_err());
    /// ```
    pub fn new(name: &str) -> Result<Self, InvalidFileName> {
        let bad = name.is_empty()
            || name.len() > 255
            || name == "."
            || name == ".."
            || name
                .bytes()
                .any(|b| b == b'/' || b == b'\\' || b == 0 || b == b':');
        if bad {
            Err(InvalidFileName)
        } else {
            Ok(Self(name.to_owned()))
        }
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is a Windows device name, with or without an extension
    /// (older Windows treats `NUL.txt` as the device too), in any case. The
    /// Windows backend gives no file such a name: many programs could
    /// neither open nor delete it.
    ///
    /// # Examples
    ///
    /// ```
    /// use store_io_platform::FileName;
    /// assert!(FileName::new("nul.txt").unwrap().is_device_name());
    /// assert!(!FileName::new("null").unwrap().is_device_name());
    /// ```
    #[must_use]
    pub fn is_device_name(&self) -> bool {
        let name = self.as_str();
        let stem = name.split('.').next().unwrap_or(name).trim_end();
        let upper = stem.to_ascii_uppercase();
        let numbered = |prefix: &str| {
            upper.strip_prefix(prefix).is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1"
                        | "2"
                        | "3"
                        | "4"
                        | "5"
                        | "6"
                        | "7"
                        | "8"
                        | "9"
                        | "\u{B9}"
                        | "\u{B2}"
                        | "\u{B3}"
                )
            })
        };
        matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || numbered("COM")
            || numbered("LPT")
    }
}

impl fmt::Debug for FileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// How a file is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    /// Direct (unbuffered) reads and writes.
    ReadWrite,
    /// Direct reads only; the handle has no write rights.
    ReadOnly,
}

/// How space is released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseHow {
    /// Deallocate (punch a hole / mark sparse and zero): space returns to the
    /// filesystem; the range must be provisioned again before use.
    Deallocate,
    /// Trim in place: allocation kept, contents undefined.
    TrimInPlace,
}

/// What makes a file the file it is, whatever its name: equal for two
/// handles, or a handle and a path, exactly when they name one file (POSIX
/// device and inode; Windows volume serial and file id). Compared, never
/// interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    /// The volume or device the file is on.
    pub volume: u64,
    /// The file on that volume.
    pub file: u128,
}

/// Facts about a byte range of a file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RangeState {
    /// Some extent in the range is allocated but unwritten.
    pub unwritten: store_io_core::evidence::Tri,
    /// Some extent in the range is shared with another file (reflink).
    pub shared: store_io_core::evidence::Tri,
    /// The range's bytes whose blocks are shared with another file, from
    /// the same reading as [`Self::shared`] (PLANNING R5.7). `None` where
    /// the platform has no such count, the extent map could not be read
    /// whole, or the file system does not mark shared extents: never read
    /// as "none shared". A file system may count a whole extent shared
    /// while any part of it is (btrfs): a count can be high, never low. It
    /// holds as the map was read: a clone or snapshot by another process
    /// can share blocks after.
    pub shared_bytes: Option<u64>,
    /// Pages of the range resident in the OS page cache, if knowable.
    pub cached_pages: Option<u64>,
    /// Valid data length covers the range (Windows), if knowable.
    pub valid_data: store_io_core::evidence::Tri,
}

/// Per-queue configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueueConfig {
    /// Maximum operations in flight.
    pub depth: u32,
    /// A hint that the caller submits several independent operations before
    /// it waits. A backend that would otherwise run them one by one inside
    /// `submit` (the Linux synchronous tier) may then run them concurrently
    /// on worker threads. `false` (the default) keeps every operation on the
    /// calling thread: the Linux backend then performs each inside `submit`
    /// on either tier, since a caller that waits for every operation gains
    /// nothing from a ring (D-104); a queue of [`Owner::Pool`] runs on the
    /// worker threads whatever this says.
    pub parallel: bool,
    /// Worker threads for the backend's shared pool, used only if this queue
    /// is the one that starts it (0 = the backend's default; a backend may
    /// cap it). A pool already running is never resized; the backend reports
    /// its size. A backend may run every queue of [`Owner::Pool`] at 0 on
    /// one pool for the process (the POSIX backend does, D-195).
    pub pool_threads: u32,
    /// Who uses the queue: one thread for its whole life, any thread that
    /// borrows it (D-081, D-083), or one thread whose operations run on the
    /// backend's worker threads (D-178). A backend may set the queue up
    /// differently for each (a thread-owned io_uring ring, the submit pool);
    /// others ignore it.
    pub owner: Owner,
}

impl QueueConfig {
    /// Sets [`Self::depth`].
    #[must_use]
    pub const fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    /// Sets [`Self::parallel`].
    #[must_use]
    pub const fn with_parallel(mut self, parallel: bool) -> Self {
        self.parallel = parallel;
        self
    }

    /// Sets [`Self::pool_threads`].
    #[must_use]
    pub const fn with_pool_threads(mut self, pool_threads: u32) -> Self {
        self.pool_threads = pool_threads;
        self
    }

    /// Sets [`Self::owner`].
    #[must_use]
    pub const fn with_owner(mut self, owner: Owner) -> Self {
        self.owner = owner;
        self
    }
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            depth: 64,
            parallel: false,
            pool_threads: 0,
            owner: Owner::Shared,
        }
    }
}

/// Who uses a queue ([`QueueConfig::owner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Owner {
    /// Borrowed by any thread, one at a time (the blocking layers' lanes).
    #[default]
    Shared,
    /// Used by one thread for its whole life (an engine-layer submitter).
    Thread,
    /// Used by one thread for its whole life, its operations run on the
    /// backend's worker threads where it has them, never inside the
    /// caller's own calls (a bulk copy's queue, D-178: where a read or
    /// write completes inside its submit, a memory-backed device's, its
    /// copy then leaves the caller's thread, so a copy's reads and writes
    /// overlap). A backend without worker threads takes it as
    /// [`Owner::Thread`].
    Pool,
}

/// Which kernel interface the Linux backend's queues use (D-082). Other
/// backends have one interface and ignore it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LinuxTier {
    /// io_uring where the kernel accepts store-io's rings (probed once per
    /// process), else the synchronous tier; the reason is reported.
    #[default]
    Auto,
    /// One blocking system call per operation (T3), inline or on the submit
    /// pool.
    Sync,
    /// io_uring rings (store-io's own binding, D-093): operations complete
    /// asynchronously and never run on kernel worker threads. Refused where
    /// the kernel refuses the rings.
    Uring,
}

/// A kernel interface for I/O ([`IoPath`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum IoInterface {
    /// Linux io_uring.
    IoUring,
    /// One blocking system call per operation (the Linux synchronous tier).
    Synchronous,
    /// Windows I/O completion ports.
    Iocp,
    /// The deterministic simulator.
    Simulator,
    /// Another backend's interface.
    Other,
}

impl fmt::Display for IoInterface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::IoUring => "io_uring",
            Self::Synchronous => "synchronous",
            Self::Iocp => "IOCP",
            Self::Simulator => "simulator",
            Self::Other => "other",
        })
    }
}

/// The kernel interface a platform's queues use, and why (reported in
/// `StoreReport`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IoPath {
    /// The interface.
    pub interface: IoInterface,
    /// Why it was chosen.
    pub reason: String,
}

impl IoPath {
    /// `interface`, chosen for `reason`.
    #[must_use]
    pub fn new(interface: IoInterface, reason: impl Into<String>) -> Self {
        Self {
            interface,
            reason: reason.into(),
        }
    }
}

/// Ends a [`Queue::wait`] from another thread (D-083): the queue's current
/// wait, or its next one if none is in progress, returns, possibly having
/// added nothing. A wake never creates, loses or repeats a completion.
pub trait Wake: Send + Sync + Clone + 'static {
    /// Wakes the queue's waiter. Cheap and never blocks.
    fn wake(&self);
}

/// A data operation. Owns its buffer until it completes.
#[derive(Debug)]
pub enum IoOp<'a, F> {
    /// Write the buffer's bytes at `offset`. `dsync` asks for durability at
    /// completion (Linux `RWF_DSYNC`; FUA in the simulator).
    Write {
        /// Target file.
        file: &'a F,
        /// Byte offset.
        offset: u64,
        /// The data; its length is the transfer size.
        buf: IoBuf,
        /// Durable at completion.
        dsync: bool,
    },
    /// Read `buf.len()` bytes at `offset` into the buffer.
    Read {
        /// Source file.
        file: &'a F,
        /// Byte offset.
        offset: u64,
        /// Destination.
        buf: IoBuf,
    },
    /// Flush the device cache for this file's data (`fdatasync`,
    /// `NtFlushBuffersFileEx(DATA_SYNC_ONLY)`, `F_FULLFSYNC`).
    FlushData {
        /// File whose data (and the device cache) is flushed.
        file: &'a F,
    },
}

/// A finished operation.
#[derive(Debug)]
pub struct Completion {
    /// The tag passed to [`Queue::submit`].
    pub tag: u64,
    /// The operation's buffer, returned (`None` for flushes).
    pub buf: Option<IoBuf>,
    /// Bytes transferred (possibly short), or the raw error.
    pub result: RawResult<usize>,
}

/// A function a queue may run over an operation's bytes where it performs
/// the operation (D-180): on a backend's worker thread, right after the
/// transfer, while the bytes are likely in that CPU's cache, so a checksum
/// costs the submitting thread nothing. See [`Queue::submit_digested`].
///
/// The bytes are split in two at a cut (where a checksummed span ends, say)
/// and `f` runs over each part; its value is opaque to the queue.
///
/// # Examples
///
/// ```
/// use store_io_platform::Digest;
/// fn sum(b: &[u8]) -> u64 {
///     b.iter().map(|&x| u64::from(x)).sum()
/// }
/// let d = Digest::new(sum, 2).apply(&[1, 2, 3, 4]);
/// assert_eq!((d.head(), d.tail()), (3, 7));
/// // A cut past the end leaves the tail empty.
/// let d = Digest::new(sum, 9).apply(&[1, 2, 3, 4]);
/// assert_eq!((d.head(), d.tail()), (10, 0));
/// ```
#[derive(Clone, Copy)]
pub struct Digest {
    f: fn(&[u8]) -> u64,
    cut: usize,
}

impl Digest {
    /// `f` over the bytes before `cut` and over the rest (`cut` past the
    /// bytes' end leaves the rest empty).
    #[must_use]
    pub const fn new(f: fn(&[u8]) -> u64, cut: usize) -> Self {
        Self { f, cut }
    }

    /// Where the bytes are split.
    #[must_use]
    pub const fn cut(&self) -> usize {
        self.cut
    }

    /// Runs the function over `bytes[..cut]` and `bytes[cut..]`, the cut
    /// taken at most `bytes.len()`. The only way to make a [`Digested`]: a
    /// value reported is always the function's output, though only
    /// contract 6 ties it to the operation's bytes.
    #[must_use]
    pub fn apply(&self, bytes: &[u8]) -> Digested {
        let (head, tail) = bytes.split_at(self.cut.min(bytes.len()));
        Digested {
            head: (self.f)(head),
            tail: (self.f)(tail),
        }
    }
}

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Digest")
            .field("cut", &self.cut)
            .finish_non_exhaustive()
    }
}

/// A [`Digest`]'s values over one operation's transferred bytes: of the
/// part before the cut and of the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digested {
    head: u64,
    tail: u64,
}

impl Digested {
    /// The value over the bytes before the cut.
    #[must_use]
    pub const fn head(&self) -> u64 {
        self.head
    }

    /// The value over the bytes from the cut on.
    #[must_use]
    pub const fn tail(&self) -> u64 {
        self.tail
    }
}

/// An operation `submit` refused; it never reached the kernel or device.
#[derive(Debug)]
pub struct Rejected {
    /// The operation's buffer, returned to the caller.
    pub buf: Option<IoBuf>,
    /// The raw error, if the refusal came from the OS (a full queue has none).
    pub raw: Option<OsError>,
}

/// An operation performed at once over borrowed memory
/// ([`Queue::perform_write`], [`Queue::perform_flush`], and their
/// [`Platform`] forms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Performed {
    /// Refused before any I/O, as [`Rejected`] (`None`: no OS error).
    Refused(Option<OsError>),
    /// Performed: bytes transferred (possibly short), or the raw error.
    Done(RawResult<usize>),
}

/// Completions collected by [`Queue::reap`] / [`Queue::wait`].
///
/// Allocated once with a fixed capacity; reaping never grows it, so the hot
/// path never allocates. Each completion may carry its operation's
/// [`Digested`] ([`Self::push_digested`], [`Self::drain_digested`]).
#[derive(Debug)]
pub struct CompletionBuf {
    items: Vec<Completion>,
    /// `digests[i]` is `items[i]`'s, kept in step by every method.
    digests: Vec<Option<Digested>>,
    cap: usize,
}

impl CompletionBuf {
    /// Creates a buffer for up to `cap` completions.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(cap),
            digests: Vec::with_capacity(cap),
            cap,
        }
    }

    /// Room left before the buffer is full.
    #[must_use]
    pub fn room(&self) -> usize {
        self.cap - self.items.len()
    }

    /// Adds a completion; returns it back if the buffer is full.
    ///
    /// # Errors
    ///
    /// The completion, when the buffer is full.
    pub fn push(&mut self, c: Completion) -> Result<(), Completion> {
        self.push_digested(c, None)
    }

    /// Adds a completion with its operation's [`Digested`], if the queue
    /// computed one (contract 6); returns the completion back if the
    /// buffer is full.
    ///
    /// # Errors
    ///
    /// The completion, when the buffer is full.
    pub fn push_digested(
        &mut self,
        c: Completion,
        digest: Option<Digested>,
    ) -> Result<(), Completion> {
        if self.items.len() == self.cap {
            return Err(c);
        }
        self.items.push(c);
        self.digests.push(digest);
        Ok(())
    }

    /// Removes and returns every collected completion, in arrival order
    /// (their digests dropped).
    pub fn drain(&mut self) -> std::vec::Drain<'_, Completion> {
        self.digests.clear();
        self.items.drain(..)
    }

    /// Removes and returns every collected completion with its digest, in
    /// arrival order.
    pub fn drain_digested(
        &mut self,
    ) -> impl ExactSizeIterator<Item = (Completion, Option<Digested>)> + '_ {
        self.items.drain(..).zip(self.digests.drain(..))
    }

    /// Number of collected completions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether nothing is collected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// A per-thread submission queue. Not `Sync`: one thread submits and reaps.
pub trait Queue {
    /// The platform's file handle type.
    type File;
    /// The queue's waker ([`Self::waker`]).
    type Waker: Wake;

    /// Submits an operation tagged with a caller value.
    ///
    /// # Errors
    ///
    /// [`Rejected`] when the operation was not submitted (queue full or an OS
    /// refusal before any I/O); its buffer is returned.
    fn submit(&mut self, op: IoOp<'_, Self::File>, tag: u64) -> Result<(), Rejected>;

    /// Submits `op` as [`Self::submit`] does, asking for `digest` of the
    /// bytes it transfers (D-180): a read's bytes read, a write's bytes
    /// written, as many as its completion's result says. A backend that runs
    /// operations on worker threads applies it there, right after the
    /// transfer, and reports it with the completion ([`CompletionBuf::drain_digested`]);
    /// one that does not reports none, and the caller digests the returned
    /// buffer itself. None is reported for a failed operation or a flush
    /// (contract 6). The function may run on a worker thread every queue
    /// of the process shares: it must be cheap and must not panic.
    ///
    /// The default submits without digesting.
    ///
    /// # Errors
    ///
    /// As [`Self::submit`].
    fn submit_digested(
        &mut self,
        op: IoOp<'_, Self::File>,
        tag: u64,
        digest: Digest,
    ) -> Result<(), Rejected> {
        let _unused = digest;
        self.submit(op, tag)
    }

    /// Moves finished completions into `out` without blocking; returns how
    /// many were added.
    fn reap(&mut self, out: &mut CompletionBuf) -> usize;

    /// Blocks until at least `min` completions have been added to `out`, or
    /// `out` is full, or nothing is left in flight, or the queue's waker
    /// fired ([`Self::waker`]; the wait may then have added nothing); returns
    /// how many were added. Never times out, and never waits for more than
    /// is in flight.
    ///
    /// # Errors
    ///
    /// The raw error if waiting itself failed (not an operation error).
    fn wait(&mut self, min: usize, out: &mut CompletionBuf) -> RawResult<usize>;

    /// Operations submitted and not yet reaped.
    fn in_flight(&self) -> usize;

    /// Whether [`Self::perform`] would perform an operation now: this queue
    /// runs every operation inside [`Self::submit`] and holds nothing. The
    /// default: never.
    fn performs(&self) -> bool {
        false
    }

    /// Performs `op` now, on the calling thread, when [`Self::performs`]:
    /// its buffer and result, exactly as its completion would carry them
    /// (the same checks first, the same faults), with no completion left
    /// behind. Otherwise the operation comes back (`Ok(Err(op))`) for
    /// [`Self::submit`]. The default never performs.
    ///
    /// # Errors
    ///
    /// [`Rejected`] as [`Self::submit`]: refused before any I/O.
    #[allow(clippy::type_complexity)]
    fn perform<'a>(
        &mut self,
        op: IoOp<'a, Self::File>,
    ) -> Result<Result<(Option<IoBuf>, RawResult<usize>), IoOp<'a, Self::File>>, Rejected> {
        Ok(Err(op))
    }

    /// [`Self::perform`] of a write of `data` at `offset` (durable at
    /// completion when `dsync`), from memory the caller lends for the call
    /// only: when [`Self::performs`], the write is done when this returns
    /// (nothing of it stays in flight), with the checks, faults and result
    /// `perform` gives the same [`IoOp::Write`]. `data` must meet the
    /// direct-I/O rules an [`IoBuf`] of the store's pool meets; memory that
    /// does not fails as such a write would (`Done(Err(EINVAL))` where the
    /// file is opened for direct I/O). `None` when the queue does not
    /// perform it (the caller then uses `perform` or `submit`). The
    /// default: never.
    fn perform_write(
        &mut self,
        _file: &Self::File,
        _offset: u64,
        _data: &[u8],
        _dsync: bool,
    ) -> Option<Performed> {
        None
    }

    /// [`Self::perform`] of an [`IoOp::FlushData`], as
    /// [`Self::perform_write`]: its result `Ok(0)` on success. The default:
    /// never.
    fn perform_flush(&mut self, _file: &Self::File) -> Option<Performed> {
        None
    }

    /// A handle another thread uses to end this queue's wait (D-083).
    fn waker(&self) -> Self::Waker;

    /// Worker threads that run this queue's operations concurrently, when
    /// the backend runs them on a pool ([`QueueConfig::parallel`],
    /// [`Owner::Pool`]): the size of the pool it runs on, which other queues
    /// may share; `None` when they run inside `submit` or in the kernel.
    fn workers(&self) -> Option<usize> {
        None
    }
}

/// A shareable handle to a backend's fine monotonic clock
/// ([`Platform::clock`]): nanoseconds, never decreasing.
pub type Clock = std::sync::Arc<dyn Fn() -> u64 + Send + Sync>;

/// What one look at the health of the drives under a file found
/// ([`HealthReader::look`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct HealthLook {
    /// Whether the backup that keeps a drive's cache through a power loss
    /// has failed: `Yes` if any drive says so, `No` only if every one was
    /// read whole and says it has not.
    pub backup_failed: store_io_core::evidence::Tri,
    /// Where the backup has failed: whether the drive reports a volatile
    /// write cache now, so that a flush means something to it. `Yes` only if
    /// every drive whose backup failed does.
    pub cache_present: store_io_core::evidence::Tri,
}

impl HealthLook {
    /// What the drives said.
    #[must_use]
    pub const fn new(
        backup_failed: store_io_core::evidence::Tri,
        cache_present: store_io_core::evidence::Tri,
    ) -> Self {
        Self {
            backup_failed,
            cache_present,
        }
    }

    /// One look at several drives under the same file, `each` one's own: every
    /// drive is asked, up to one whose backup has failed and that reports no
    /// cache, which no other answer changes. One that could not be read
    /// hides no other's failed backup.
    ///
    /// # Errors
    ///
    /// The first drive's error, where none says that its backup has failed.
    pub fn of_all(each: impl IntoIterator<Item = RawResult<Self>>) -> RawResult<Self> {
        use store_io_core::evidence::Tri;
        let (mut all, mut unread): (Option<Self>, _) = (None, None);
        for one in each {
            match one {
                Ok(one) if (one.backup_failed, one.cache_present) == (Tri::Yes, Tri::No) => {
                    return Ok(one);
                }
                Ok(one) => all = Some(all.map_or(one, |a| a.join(one))),
                Err(e) => unread = unread.or(Some(e)),
            }
        }
        match (all, unread) {
            (Some(a), _) if a.backup_failed == Tri::Yes => Ok(a),
            (_, Some(e)) => Err(e),
            (all, None) => Ok(all.unwrap_or(Self::new(Tri::Unknown, Tri::Unknown))),
        }
    }

    /// This look and that at another drive under the same file, as one: a
    /// file is as safe as the worst of them.
    #[must_use]
    pub const fn join(self, other: Self) -> Self {
        use store_io_core::evidence::Tri::{No, Unknown, Yes};
        match (self.backup_failed, other.backup_failed) {
            (Yes, Yes) => Self {
                backup_failed: Yes,
                cache_present: match (self.cache_present, other.cache_present) {
                    (No, _) | (_, No) => No,
                    (Unknown, _) | (_, Unknown) => Unknown,
                    (Yes, Yes) => Yes,
                },
            },
            (Yes, _) => self,
            (_, Yes) => other,
            (Unknown, _) => self,
            _ => other,
        }
    }
}

/// Reads the health of the drives under one file
/// ([`Platform::health_reader`]), as often as it is asked: from the drives
/// each time, nothing kept.
pub trait HealthReader: Send {
    /// One look. It may take milliseconds, and a drive that does not answer
    /// may keep it for good: the engine calls it on a thread of its own.
    ///
    /// # Errors
    ///
    /// The raw error if a drive could not be asked; it says nothing about
    /// the drive.
    fn look(&mut self) -> RawResult<HealthLook>;
}

/// A platform backend.
pub trait Platform: Send + Sync + 'static {
    /// Open file handle (closed on drop).
    type File: Send + Sync;
    /// Open directory handle.
    type Dir: Send + Sync;
    /// Held ownership lock (released on drop, after in-flight I/O on the
    /// locked file has completed).
    type Lock: Send + Sync;
    /// Per-thread queue.
    type Queue: Queue<File = Self::File>;

    /// Opens a directory; with `create`, creates it if missing and syncs its
    /// parent (the directory holding its entry), also when it already exists
    /// (an earlier attempt may have died before the sync). For an existing
    /// directory, a parent that cannot be synced on that volume (no
    /// directory flush: unsupported; read-only on macOS; on Windows not
    /// openable for it or write-protected) is not an error. A directory this
    /// call made is removed again if its sync fails (POSIX: also its open),
    /// when it is still the one made.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn open_dir(&self, path: &Path, create: bool) -> RawResult<Self::Dir>;

    /// Creates a new file exclusively (fails if it exists), mode 0600.
    ///
    /// # Errors
    ///
    /// The raw error; the file does not exist afterwards unless creation
    /// itself succeeded.
    fn create_file(&self, dir: &Self::Dir, name: &FileName) -> RawResult<Self::File>;

    /// Opens an existing file for direct I/O.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn open_file(&self, dir: &Self::Dir, name: &FileName, mode: FileMode) -> RawResult<Self::File>;

    /// Atomically replaces `to` with `from` in the same directory. The file
    /// handle is the open `from` (Windows renames by handle).
    ///
    /// # Errors
    ///
    /// The raw error. After a failure the rename may or may not have
    /// happened; the engine treats it as durability-unknown, unless
    /// [`Self::refused_unchanged`] says that nothing changed.
    fn rename_replace(
        &self,
        dir: &Self::Dir,
        from: &FileName,
        to: &FileName,
        file: &Self::File,
    ) -> RawResult<()>;

    /// Whether a crash may leave neither the old file nor the new under
    /// `to` after [`Self::rename_replace`] or [`Self::rename_across`],
    /// because the file system makes such a rename durable in steps (NTFS:
    /// the old name goes, then the file gets it). The engine then says
    /// beforehand, by a name, what the rename is to do, and finishes it
    /// after a crash. A rename to a free name must be one step
    /// ([`Self::rename_noreplace`]), and the changes of names on one file
    /// system durable in the order made. False by default.
    fn replaces_in_steps(&self) -> bool {
        false
    }

    /// The names in `dir` that contain `part` (plain ASCII, no wildcard),
    /// where [`Self::replaces_in_steps`] holds: what a crash may have left
    /// to finish. None by default.
    ///
    /// # Errors
    ///
    /// The OS error of reading the directory.
    fn names_containing(&self, _dir: &Self::Dir, _part: &str) -> RawResult<Vec<FileName>> {
        Ok(Vec::new())
    }

    /// Whether [`Self::rename_replace_closed`] works: a rename by name,
    /// with no handle open on `from` (POSIX `renameat`), so a caller may
    /// close a file before renaming it. False by default (Windows renames
    /// by handle). Override both or neither: a platform answering true
    /// whose [`Self::rename_replace_closed`] returns `None` poisons a
    /// directory batch at its first rename (and fails a debug assertion).
    fn renames_by_name(&self) -> bool {
        false
    }

    /// [`Self::rename_replace`] with no handle open on `from`, where
    /// [`Self::renames_by_name`] holds; `None` elsewhere (the default).
    /// After a failure the rename may or may not have happened, as for
    /// [`Self::rename_replace`].
    fn rename_replace_closed(
        &self,
        _dir: &Self::Dir,
        _from: &FileName,
        _to: &FileName,
    ) -> Option<RawResult<()>> {
        None
    }

    /// Renames `from` to `to` in the same directory, refusing if `to`
    /// exists (the platform's "already exists" error, nothing renamed): a
    /// rename that can never replace a file another process created after
    /// the caller looked. Atomic where the system has such a rename (Linux
    /// `RENAME_NOREPLACE`, Windows); elsewhere a hard link named `to` made
    /// to the file, the directory flushed, then `from` removed, so a crash
    /// may leave both names on the file (never neither). The file handle is
    /// the open `from` (Windows renames by handle).
    ///
    /// # Errors
    ///
    /// The raw error. After any other failure the file may be under `from`,
    /// under `to`, or (the link fallback) under both; the engine treats it
    /// as durability-unknown.
    fn rename_noreplace(
        &self,
        dir: &Self::Dir,
        from: &FileName,
        to: &FileName,
        file: &Self::File,
    ) -> RawResult<()>;

    /// Renames `from` in `from_dir` to `to` in `to_dir`, atomically
    /// replacing a file named `to` (PLANNING R5.7's swap): POSIX
    /// `renameat`; Windows a POSIX-semantics rename by the open `file`,
    /// `from`'s, opened [`FileMode::ReadWrite`] (a read-only handle cannot
    /// rename there), under which open handles of the replaced file keep
    /// working. Windows renames the handle's file wherever it now is, so a
    /// call repeated after a rename that happened renames it over its own
    /// name, where POSIX finds no `from`. Both directories on one file
    /// system, else the platform's cross-device error
    /// ([`store_io_core::errno::is_cross_device`]).
    ///
    /// Neither directory is synced: the rename is durable once both are
    /// ([`Self::sync_dir`]), `to_dir` first. On a file system that makes
    /// each directory durable alone (the simulator), a crash after only
    /// `to_dir`'s sync leaves the file under both names, and after only
    /// `from_dir`'s under neither (`to` naming the replaced file); one
    /// that commits the rename whole (ext4, XFS, NTFS) leaves it under one
    /// name. Where both names are already the one file, the outcome is the
    /// platform's (POSIX does nothing; Windows and a case-insensitive
    /// macOS volume may not): a caller does not rename then, it compares
    /// identities ([`Self::path_identity`]) and unlinks the name it no
    /// longer wants. `None` where the platform has no such rename (the
    /// default; on Windows a volume without POSIX-semantics renames, whose
    /// legacy rename fails while the replaced file is open).
    ///
    /// # Errors
    ///
    /// `Some(Err)`: the raw error; after a failure the file may be under
    /// either name (the caller treats it as durability-unknown, unless
    /// [`Self::refused_unchanged`] says that nothing changed).
    fn rename_across(
        &self,
        _from_dir: &Self::Dir,
        _from: &FileName,
        _to_dir: &Self::Dir,
        _to: &FileName,
        _file: &Self::File,
    ) -> Option<RawResult<()>> {
        None
    }

    /// Removes a file.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn unlink(&self, dir: &Self::Dir, name: &FileName) -> RawResult<()>;

    /// Whether a rename over a name in `dir` ([`Self::rename_replace`],
    /// [`Self::rename_replace_closed`], [`Self::rename_across`] into it), or
    /// a remove there, that failed with `raw` is known to have changed
    /// nothing. True only for an error the file system gives before its
    /// first change: a network or user-space one may replace a file in
    /// steps, and refuse after the first. False by default: the engine then
    /// takes the change's outcome as unknown. Asked after a failure only.
    fn refused_unchanged(&self, _dir: &Self::Dir, _raw: OsError) -> bool {
        false
    }

    /// Makes the directory's entries durable. An unsupported directory flush
    /// is an error, never success.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn sync_dir(&self, dir: &Self::Dir) -> RawResult<()>;

    /// Bytes this process may still write to the file system holding
    /// `dir`: the blocks free to an unprivileged writer on Linux
    /// (`fstatvfs`: `f_bavail * f_frsize`) and macOS (`fstatfs`: `f_bavail *
    /// f_bsize`, its counts 64 bits wide), user and group quotas not
    /// counted; the volume's bytes available to the caller on Windows (its
    /// quota counted); in the simulator its capacity less the files a directory entry still names. A hint for a check before a
    /// large write (an import's), never a reservation: another writer may
    /// take the space meanwhile, and a quota may refuse the write first.
    ///
    /// # Errors
    ///
    /// The OS error of the query.
    fn free_space(&self, dir: &Self::Dir) -> RawResult<u64>;

    /// Whether `dir` holds no entry (`.` and `..` aside): no file, no
    /// directory, nothing else, hidden and system entries counted (so a
    /// volume's root, which holds `lost+found` or `System Volume
    /// Information`, is never empty, nor is a folder a file manager wrote
    /// its `.DS_Store` or `desktop.ini` into). Read through `dir` itself.
    ///
    /// # Errors
    ///
    /// The OS error of reading the directory.
    fn dir_is_empty(&self, dir: &Self::Dir) -> RawResult<bool>;

    /// A coarse monotonic clock in milliseconds (resolution 1-16 ms) that
    /// never decreases. Cold: read only by queries such as
    /// `oldest_outstanding`, never on the I/O path.
    fn monotonic_ms(&self) -> u64;

    /// A fine monotonic clock in nanoseconds that never decreases, from
    /// one origin across the process's threads. Allowed on the I/O path
    /// (pacing reads it at commit barriers): a user-space read where the
    /// operating system offers one (Linux's vDSO, Windows's performance
    /// counter, macOS's uptime clock). Deterministic in the simulator.
    fn monotonic_ns(&self) -> u64;

    /// The clock [`Self::monotonic_ns`] reads, as a handle the engine keeps
    /// (PLANNING R5.4): the same values as `monotonic_ns`, from the same
    /// origin. A store calls it at every barrier and, on a power-safe store,
    /// every durable write (fewer given [`Self::coarse_clock`]), with engine
    /// locks held: so it must be cheap (a user-space read where the system
    /// offers one), never block, never take a lock the I/O path might hold,
    /// and never panic.
    fn clock(&self) -> Clock;

    /// A coarse reading of [`Self::clock`]'s clock, cheaper than it: the
    /// same origin, never ahead of it, normally behind it by at most one
    /// scheduler tick (milliseconds; longer only while the system's
    /// timekeeping stalls). The engine uses it only to tell that a commit's
    /// activity mark is not yet due, so that the commit need not read the
    /// fine clock (D-188). `None` (the default) where the backend has no
    /// such clock: every commit then reads the fine one. The same rules as
    /// [`Self::clock`] apply.
    fn coarse_clock(&self) -> Option<Clock> {
        None
    }

    /// A clock in nanoseconds that goes on while the machine sleeps, unlike
    /// [`Self::clock`], which may stop then: the age of a look at a drive's
    /// health is read from it. The rules of [`Self::clock`] apply; a
    /// resolution of milliseconds is enough. `None` (the default) where the
    /// backend has none: a look then counts as too old at once.
    fn sleep_clock(&self) -> Option<Clock> {
        None
    }

    /// Restricts the calling thread to the CPUs of NUMA node `node`
    /// (PLANNING R5.11: a store's flush thread, beside its buffers, when
    /// the store is asked to place them). Linux: the node's `cpulist` from
    /// sysfs, then `sched_setaffinity`; Windows: the node's processors in
    /// its primary processor group (`GetNumaNodeProcessorMaskEx`, then
    /// `SetThreadGroupAffinity`), so a node spanning several groups is
    /// limited to its first. `None` where the platform cannot (the
    /// default; macOS has no thread placement), never an error the
    /// engine fails on: it reports the outcome.
    ///
    /// # Errors
    ///
    /// `Some(Err)`: the raw error (a node that does not exist, or whose
    /// CPUs this process may not run on).
    fn set_thread_node(&self, node: u16) -> Option<RawResult<()>> {
        let _ = node;
        None
    }

    /// The scope device identities of this backend are unique in: two
    /// identities, file-system devices or volumes from backends of
    /// different scopes never name one device. 0 for every backend on real
    /// devices; the simulator's world (each world's devices are its own).
    fn identity_scope(&self) -> u64 {
        0
    }

    /// A queue as [`Platform::queue`] makes it, with `file` registered with
    /// it where the backend can (D-078, D-107: an io_uring direct descriptor
    /// on a thread-owned ring, used by reads only), so an operation on `file`
    /// may skip the per-operation file lookup in the kernel. Best effort: a
    /// backend that
    /// cannot or will not register returns a plain queue (the default), and
    /// an operation on any other file works as on a plain queue. The queue
    /// keeps the file it registered open for as long as it lives.
    ///
    /// # Errors
    ///
    /// As [`Platform::queue`] (a refused registration is not an error).
    fn queue_registered(&self, cfg: QueueConfig, file: &Self::File) -> RawResult<Self::Queue> {
        let _ = file;
        self.queue(cfg)
    }

    /// Whether flushes may run concurrently on separate handles of one file
    /// (D-124). Both must hold: a flush through any handle persists every
    /// write that completed through **any** handle of the file before the
    /// flush began (file systems flush the file, not the handle); and a
    /// flush reports every write-back failure since the previous flush **on
    /// the same handle**, independently of flushes on other handles (Linux
    /// 4.16 and later: the error sequence is kept per open file
    /// description, and a handle opened after an unseen error still sees
    /// it). False by default: one flush in flight.
    fn flush_errors_per_handle(&self) -> bool {
        false
    }

    /// A second handle on the very file `file` is (never another file that
    /// has since taken its name), read-write, with an open file description
    /// of its own and no lock: what a store's extra flush slots flush
    /// through (D-124). `None` where the platform cannot (the default).
    fn reopen(&self, file: &Self::File) -> Option<Self::File> {
        let _ = file;
        None
    }

    /// The kernel interface this platform's queues use, and why.
    fn io_path(&self) -> IoPath {
        IoPath::new(IoInterface::Other, "the backend's only interface")
    }

    /// Takes the exclusive ownership lock on an open file. At most one lock
    /// (exclusive or shared) may be held per handle: on Linux a second lock
    /// on the same handle shares the first's open file description, and
    /// releasing either releases both.
    ///
    /// # Errors
    ///
    /// The raw error (another holder reports the platform's "would block").
    fn lock_exclusive(&self, file: &Self::File) -> RawResult<Self::Lock>;

    /// Takes the shared (reader) ownership lock on an open file, which may
    /// be read-only. Shared holders coexist; a shared holder and an exclusive
    /// holder exclude each other. At most one lock per handle (see
    /// [`Self::lock_exclusive`]).
    ///
    /// # Errors
    ///
    /// The raw error (an exclusive holder reports the platform's "would
    /// block").
    fn lock_shared(&self, file: &Self::File) -> RawResult<Self::Lock>;

    /// Sets the file's size to exactly `len` bytes, truncating or extending
    /// with zeros. The data transfers stay block-aligned; only the size
    /// moves. A metadata change: durable after [`Self::flush_all`].
    ///
    /// # Errors
    ///
    /// The raw error.
    fn set_len(&self, file: &Self::File, len: u64) -> RawResult<()>;

    /// Allocates real blocks up to `len` bytes, so the file size becomes
    /// `len`. A file already at least `len` long is left as it is: this never
    /// shrinks a file (that is [`Self::set_len`]).
    /// Never leaves unwritten extents' contents readable as other files' data.
    ///
    /// # Errors
    ///
    /// The raw error (out of space reports the platform's ENOSPC equivalent).
    fn allocate(&self, file: &Self::File, len: u64) -> RawResult<()>;

    /// Allocates real blocks for `[offset, offset + len)`, inside the file:
    /// its size never changes, and bytes already written stay as they are.
    /// Blocks it allocates read as zeros until written (an unwritten extent
    /// on Linux), never another file's data. For space a write will need
    /// later without writing it now (format 2's capped regions): that holds
    /// on a file system that overwrites in place; one that copies on write
    /// (btrfs, ZFS) or a range sharing blocks with another file (a reflink)
    /// may still allocate when the range is written. A length of 0 inside
    /// the file or at its end does nothing.
    ///
    /// # Errors
    ///
    /// The raw error: out of space as the platform's ENOSPC equivalent; a
    /// range past the end of the file as EINVAL's (Windows:
    /// `ERROR_INVALID_PARAMETER`); a read-only handle (`EBADF`,
    /// `ERROR_ACCESS_DENIED`); a file system that cannot allocate inside a
    /// file (Linux `EOPNOTSUPP`: ext4 without extents, NFS before 4.2, many
    /// FUSE file systems; macOS `ENOTSUP`, always: `F_PREALLOCATE` only
    /// extends a file) or a file whose space a write may still need to
    /// allocate (Windows: sparse, compressed or integrity-stream files,
    /// `ERROR_NOT_SUPPORTED`) as unsupported.
    fn allocate_range(&self, file: &Self::File, offset: u64, len: u64) -> RawResult<()>;

    /// Current file size.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn size(&self, file: &Self::File) -> RawResult<u64>;

    /// Releases a range.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn release_range(
        &self,
        file: &Self::File,
        offset: u64,
        len: u64,
        how: ReleaseHow,
    ) -> RawResult<()>;

    /// Reports extent and cache state for a range.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn range_state(&self, file: &Self::File, offset: u64, len: u64) -> RawResult<RangeState>;

    /// Shares `len` bytes of `from` at `from_offset` into `to` at
    /// `to_offset` without copying them: both files then name the same
    /// blocks until either writes them (PLANNING R5.7: Linux
    /// `FICLONERANGE`, Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE`).
    /// Offsets and length are multiples of the file system's block, and
    /// both ranges lie inside their files (else an error: a clone never
    /// grows `to`, as long as the caller keeps both sizes still during the
    /// call). A length of 0 inside both does nothing. The bytes are
    /// `from`'s as they read now; the target's new mapping is durable
    /// after a flush of `to` ([`Self::flush_all`]). Never a copy: `None`
    /// where the platform has no range clone (the default; macOS clones
    /// whole files only).
    ///
    /// Left to the platform, so a caller relies on none of them: a clone
    /// inside one file, one of a range already shared with `to` (the
    /// simulator refuses both, Linux allows them), whether an empty
    /// request's alignment is checked, and which error comes first when
    /// several apply.
    ///
    /// # Errors
    ///
    /// `Some(Err)`: the raw error; a file system that cannot share blocks,
    /// or two files on different file systems, as the platform reports
    /// them (Linux `EOPNOTSUPP`, `ENOTTY`, `EXDEV`; Windows
    /// `ERROR_NOT_SUPPORTED`: [`store_io_core::errno::is_clone_unsupported`]);
    /// a `to` opened read-only (Linux `EBADF`).
    fn clone_range(
        &self,
        _from: &Self::File,
        _from_offset: u64,
        _to: &Self::File,
        _to_offset: u64,
        _len: u64,
    ) -> Option<RawResult<()>> {
        None
    }

    /// The block [`Self::clone_range`]'s offsets and length must be
    /// multiples of on `file`'s file system, as far as the platform can
    /// tell (Linux: `fstatfs`'s `f_bsize`, the file system's block on XFS,
    /// btrfs and bcachefs; a file system that wants another alignment
    /// refuses the clone, `EINVAL`). `Ok(None)` where the platform does not
    /// tell it or has no range clone (the default): a caller then cannot
    /// know a clone's ranges are aligned, and asks for none.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn clone_block(&self, _file: &Self::File) -> RawResult<Option<u64>> {
        Ok(None)
    }

    /// Gives `[offset, offset + len)` blocks of its own where it shares
    /// them with another file, the bytes unchanged (Linux
    /// `FALLOC_FL_UNSHARE_RANGE`): later writes there overwrite in place.
    /// The range lies inside the file (else an error); a length of 0
    /// inside it does nothing. It allocates (on Linux the range's holes
    /// too), so it can fail for want of space; the new mapping is durable
    /// after [`Self::flush_all`]. `None` where the platform has no such
    /// call (the default).
    ///
    /// # Errors
    ///
    /// `Some(Err)`: the raw error; out of space as the platform's ENOSPC.
    fn unshare_range(&self, _file: &Self::File, _offset: u64, _len: u64) -> Option<RawResult<()>> {
        None
    }

    /// Makes data and metadata durable (fsync / FlushFileBuffers / F_FULLFSYNC).
    ///
    /// # Errors
    ///
    /// The raw error.
    fn flush_all(&self, file: &Self::File) -> RawResult<()>;

    /// Whether [`Self::perform_write`] and [`Self::perform_flush`] perform
    /// (D-184): fixed for the platform's life. The default: false.
    fn performs_inline(&self) -> bool {
        false
    }

    /// [`Queue::perform_write`] without a queue, on any thread at once: a
    /// write of `data` at `offset` (durable at completion when `dsync`) from
    /// memory the caller lends for the call only, done when this returns,
    /// with the checks, faults and result `Queue::perform_write` gives on a
    /// queue of this platform made with [`QueueConfig::default`] (there is
    /// no queue, so no room to run out of). `data` must meet the direct-I/O
    /// rules, as there. `None` exactly when not [`Self::performs_inline`].
    /// The default: never.
    fn perform_write(
        &self,
        _file: &Self::File,
        _offset: u64,
        _data: &[u8],
        _dsync: bool,
    ) -> Option<Performed> {
        None
    }

    /// [`Queue::perform_flush`] without a queue, as [`Self::perform_write`]:
    /// a data flush, its result `Ok(0)` on success. The default: never.
    fn perform_flush(&self, _file: &Self::File) -> Option<Performed> {
        None
    }

    /// Gathers raw evidence about the file's filesystem, stack and device.
    ///
    /// # Errors
    ///
    /// The raw error if nothing could be learned at all; partial evidence is
    /// returned with `missing` set.
    fn probe(&self, dir: &Self::Dir, file: &Self::File) -> RawResult<Evidence>;

    /// What reads the health of the drives `file` lives on, again and again
    /// while a store is open; it keeps open what it asks. A system may ask
    /// for the right to it at every look (Linux does: `CAP_SYS_ADMIN`).
    /// `None` (the default) where this backend cannot ask: a store classed
    /// `PowerSafe` then gives `FlushRequired` receipts, with flushes, once
    /// its look at open is too old.
    ///
    /// # Errors
    ///
    /// The raw error if a drive could not be opened.
    fn health_reader(
        &self,
        _dir: &Self::Dir,
        _file: &Self::File,
    ) -> RawResult<Option<Box<dyn HealthReader>>> {
        Ok(None)
    }

    /// The physical devices `file` lives on: the identity part of
    /// [`Self::probe`] alone, with no flush and no device query that could
    /// send one. Never fails: what cannot be read makes the identity
    /// incomplete.
    fn device_identity(&self, dir: &Self::Dir, file: &Self::File) -> DeviceIdentity;

    /// The identity of an open file.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn file_identity(&self, file: &Self::File) -> RawResult<FileIdentity>;

    /// The identity of the file `name` in `dir` names now (following the
    /// same links [`Self::open_file`] follows).
    ///
    /// # Errors
    ///
    /// The raw error (`name` names nothing: the platform's "not found").
    fn path_identity(&self, dir: &Self::Dir, name: &FileName) -> RawResult<FileIdentity>;

    /// Creates a queue for the calling thread.
    ///
    /// # Errors
    ///
    /// The raw error.
    fn queue(&self, cfg: QueueConfig) -> RawResult<Self::Queue>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every drive is asked, also after one that could not be read, and that
    /// one hides no failed backup, before it or behind it; without one, its
    /// error is told, the first of several. After an answer that nothing
    /// changes nobody else is asked: the next may never answer.
    #[test]
    fn test_a_drive_that_cannot_be_read_hides_no_failed_backup() {
        use store_io_core::evidence::Tri::{No, Unknown, Yes};
        let error = |code| {
            Err(OsError {
                code,
                source: store_io_core::error::OsErrorSource::Sim,
            })
        };
        let says = |b, c| Ok(HealthLook::new(b, c));
        let good = says(No, Unknown);
        let failed = says(Yes, No);
        let cached = says(Yes, Yes);
        let cases = [
            (vec![failed, error(5)], failed),
            (vec![cached, error(5)], cached),
            (vec![cached, error(5), failed], failed),
            (vec![cached, good], cached),
            (vec![error(5), failed], failed),
            (vec![good, error(5), good, error(6), failed], failed),
            (vec![failed, error(5), says(Yes, Yes)], failed),
            (vec![good, error(5)], error(5)),
            (vec![error(5), says(Unknown, Unknown), error(6)], error(5)),
            (vec![good, good], good),
            (vec![], says(Unknown, Unknown)),
        ];
        for (each, want) in cases {
            let mut asked = 0;
            let got = HealthLook::of_all(each.iter().map(|one| {
                asked += 1;
                *one
            }));
            assert_eq!(got, want, "{each:?}");
            let last = each.iter().position(|one| *one == failed);
            assert_eq!(asked, last.map_or(each.len(), |at| at + 1), "{each:?}");
        }
    }

    /// Over every pair of drives: a failed backup is told whatever the other
    /// says, `No` only when both say so, and a cache counts as reported only
    /// where every drive whose backup failed reports one.
    #[test]
    fn test_looks_at_several_drives_join_to_the_worst() {
        use store_io_core::evidence::Tri::{self, No, Unknown, Yes};
        const ALL: [Tri; 3] = [Yes, No, Unknown];
        let looks = ALL.map(|f| ALL.map(|c| HealthLook::new(f, c)));
        for a in looks.iter().flatten() {
            for b in looks.iter().flatten() {
                let j = a.join(*b);
                let backups = [a.backup_failed, b.backup_failed];
                let want = if backups.contains(&Yes) {
                    Yes
                } else if backups.contains(&Unknown) {
                    Unknown
                } else {
                    No
                };
                assert_eq!(j.backup_failed, want, "{a:?} {b:?}");
                if want == Yes {
                    let caches: Vec<Tri> = [a, b]
                        .iter()
                        .filter(|l| l.backup_failed == Yes)
                        .map(|l| l.cache_present)
                        .collect();
                    let want = if caches.contains(&No) {
                        No
                    } else if caches.contains(&Unknown) {
                        Unknown
                    } else {
                        Yes
                    };
                    assert_eq!(j.cache_present, want, "{a:?} {b:?}");
                    assert_eq!(b.join(*a), j);
                }
            }
        }
    }

    #[test]
    fn test_queue_config_builders_set_their_fields() {
        let c = QueueConfig::default()
            .with_depth(9)
            .with_parallel(true)
            .with_pool_threads(3)
            .with_owner(Owner::Pool);
        assert_eq!(
            (c.depth, c.parallel, c.pool_threads, c.owner),
            (9, true, 3, Owner::Pool)
        );
    }

    #[test]
    fn test_file_name_rejects_escapes_and_separators() {
        for bad in ["", ".", "..", "a/b", "a\\b", "c:x", "nul\0"] {
            assert!(FileName::new(bad).is_err(), "{bad:?}");
        }
        assert!(FileName::new(&"x".repeat(256)).is_err());
        assert_eq!(
            FileName::new("store.sio").map(|n| n.as_str().to_owned()),
            Ok("store.sio".to_owned())
        );
    }

    #[test]
    fn test_completion_buf_keeps_digests_with_their_completions() {
        fn len(b: &[u8]) -> u64 {
            b.len() as u64
        }
        let c = |tag| Completion {
            tag,
            buf: None,
            result: Ok(0),
        };
        let mut out = CompletionBuf::with_capacity(3);
        let d = Digest::new(len, 3).apply(&[0; 10]);
        assert!(out.push(c(1)).is_ok());
        assert!(out.push_digested(c(2), Some(d)).is_ok());
        assert!(out.push(c(3)).is_ok());
        assert!(out.push_digested(c(4), Some(d)).is_err());
        let got: Vec<_> = out.drain_digested().map(|(c, d)| (c.tag, d)).collect();
        assert_eq!(got, [(1, None), (2, Some(d)), (3, None)]);
        assert_eq!((d.head(), d.tail()), (3, 7));
        // `drain` drops the digests with their completions.
        assert!(out.push_digested(c(5), Some(d)).is_ok());
        assert_eq!(out.drain().count(), 1);
        assert!(out.push(c(6)).is_ok());
        let got: Vec<_> = out.drain_digested().map(|(c, d)| (c.tag, d)).collect();
        assert_eq!(got, [(6, None)]);
    }

    #[test]
    fn test_completion_buf_never_grows() {
        let mut b = CompletionBuf::with_capacity(1);
        assert!(
            b.push(Completion {
                tag: 1,
                buf: None,
                result: Ok(0)
            })
            .is_ok()
        );
        assert!(
            b.push(Completion {
                tag: 2,
                buf: None,
                result: Ok(0)
            })
            .is_err()
        );
        assert_eq!(b.room(), 0);
        assert_eq!(b.drain().map(|c| c.tag).collect::<Vec<_>>(), vec![1]);
        assert!(b.is_empty());
    }
}
