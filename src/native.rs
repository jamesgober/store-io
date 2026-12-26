//! The simple API on the operating system's native backend.

use std::ops::Deref;
use std::path::Path;

use store_io_core::decide::{Trust, decide};
use store_io_core::error::{Error, ErrorContext, Named, NotWrittenCause, Op, OsError};
use store_io_platform::{FileName, LinuxTier, Platform};

use crate::{
    CopyOptions, CopyReport, FileSinkOptions, FileSourceOptions, ImportError, ImportOptions,
    ImportReport, ImportSource, NativePlatform, Probe, ShareBlocks, SharedCopy, StoreOptions,
    StoreSinkOptions, SwapReport,
};

/// The native platform on the kernel interface `tier` asks for (D-082;
/// only Linux has a choice).
fn platform(tier: LinuxTier) -> Result<NativePlatform, Error> {
    #[cfg(target_os = "linux")]
    {
        NativePlatform::with_tier(tier).map_err(|raw| io(Op::Queue, raw))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tier;
        Ok(NativePlatform::new())
    }
}

/// Paths accepted by the simple API.
fn path_of<P: AsRef<Path> + ?Sized>(p: &P) -> &Path {
    p.as_ref()
}

/// A region store-io appends to (see [`store_io_engine::AppendRegion`]).
pub type AppendRegion = store_io_engine::AppendRegion<NativePlatform>;
/// A region of caller-addressed blocks (see [`store_io_engine::PageRegion`]).
pub type PageRegion = store_io_engine::PageRegion<NativePlatform>;
/// A region of logical pages changed by transactions (see
/// [`store_io_engine::ShadowRegion`]).
pub type ShadowRegion = store_io_engine::ShadowRegion<NativePlatform>;
/// One version of a shadow region, held for reading (see
/// [`store_io_engine::ShadowSnapshot`]).
pub type ShadowSnapshot = store_io_engine::ShadowSnapshot<NativePlatform>;
/// A transaction on a shadow region (see
/// [`store_io_engine::ShadowTransaction`]).
pub type ShadowTransaction = store_io_engine::ShadowTransaction<NativePlatform>;
/// A small object committed atomically (see [`store_io_engine::Slot`]).
pub type Slot = store_io_engine::Slot<NativePlatform>;
/// Many appends, one barrier (see [`store_io_engine::AppendBatch`]).
pub type AppendBatch = store_io_engine::AppendBatch<NativePlatform>;
/// An append region claimed for write combining (see
/// [`store_io_engine::CombiningRegion`]).
pub type CombiningRegion = store_io_engine::CombiningRegion<NativePlatform>;
/// Many page writes, one barrier (see [`store_io_engine::PageBatch`]).
pub type PageBatch = store_io_engine::PageBatch<NativePlatform>;
/// Space set aside for provisioning (see [`store_io_engine::Reservation`]).
pub type Reservation = store_io_engine::Reservation<NativePlatform>;
/// Many reads and writes in flight from one thread, without blocking (see
/// [`store_io_engine::Submitter`]); from [`Store::submitter`](store_io_engine::Store::submitter).
pub type Submitter = store_io_engine::Submitter<NativePlatform>;
/// Stores on several devices, made durable together (see
/// [`store_io_engine::StoreSet`]); built from [`Store`]s.
pub type StoreSet = store_io_engine::StoreSet<NativePlatform>;

/// A region's bytes in order as owned chunks (`read_stream` on a region).
pub type ReadStream = store_io_engine::ReadStream<NativePlatform>;

/// One range for `Store::prefetch` (`stream_range` on a region).
pub type StreamRange<'a> = store_io_engine::StreamRange<'a, NativePlatform>;

/// An export written to a directory ([`file_sink`]).
pub type FileSink = store_io_engine::FileSink<NativePlatform>;
/// An export read back from a directory ([`file_source`]).
pub type FileSource = store_io_engine::FileSource<NativePlatform>;
/// An export restored straight into a new store ([`store_sink`]).
pub type StoreSink = store_io_engine::StoreSink<NativePlatform>;

/// A store: one container file in a directory of its own, on one device.
///
/// Every method of [`store_io_engine::Store`] is available through `Deref`:
/// provisioning and looking up regions and slots, `reserve`, `space`,
/// `report`, `poison`.
///
/// ```no_run
/// use store_io::{Store, StoreOptions};
///
/// let store = Store::create("data/orders", StoreOptions::default())?;
/// println!("{}", store.report());
/// drop(store);
/// let store = Store::open("data/orders")?;
/// let wal = store.append_region("wal");
/// # let _ = wal;
/// # Ok::<(), store_io::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct Store(store_io_engine::Store<NativePlatform>);

impl Store {
    /// Creates a new store in `path` (the directory is created if needed).
    /// The device is probed first: unsafe or unverified devices are refused
    /// unless `opts.trust` attests or overrides (and then every receipt is
    /// labelled accordingly).
    ///
    /// # Errors
    ///
    /// `AlreadyExists`, `UnsafeDevice`, `Unverified`, `NoSpace`, `Io`.
    pub fn create(path: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, Error> {
        Self::create_with_host(path, opts, crate::HostOptions::default())
    }

    /// [`Self::create`], placed and registered as `host` asks: with
    /// [`NumaPolicy::DeviceNode`](crate::NumaPolicy::DeviceNode) the pool
    /// on the device's NUMA node and the flush thread on its CPUs, and
    /// `host`'s [`Registrar`](crate::Registrar) told of every arena the
    /// store maps. What placement did is in `report().numa`; it never fails
    /// the create.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    pub fn create_with_host(
        path: impl AsRef<Path>,
        opts: StoreOptions,
        host: crate::HostOptions,
    ) -> Result<Self, Error> {
        store_io_engine::Store::create_with_host(
            platform(opts.linux_tier)?,
            path_of(&path),
            opts,
            host,
        )
        .map(Self)
    }

    /// Opens an existing store for writing, with default options. Takes the
    /// ownership lock, waits out a dead owner's writes, and verifies every
    /// region against its header. Append regions must be positioned with
    /// `resume_at` before the first append.
    ///
    /// # Errors
    ///
    /// `NotFound`, `Locked`, `UnsafeDevice`, `Unverified`, `Corruption`,
    /// `DurabilityUnknown` (a dead owner's writes could not be made
    /// durable), `Io`; `Unsupported(FormatVersion)` for a newer format and for a
    /// store of container format 1 (before 0.5), which opens read-only
    /// ([`Self::open_readonly`]) and moves to format 2 by [`copy_store`]
    /// (`store-io copy`).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path, StoreOptions::default())
    }

    /// Opens an existing store for writing with explicit options.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_with(path: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, Error> {
        Self::open_with_host(path, opts, crate::HostOptions::default())
    }

    /// [`Self::open_with`], placed and registered as `host` asks (see
    /// [`Self::create_with_host`]).
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_with_host(
        path: impl AsRef<Path>,
        opts: StoreOptions,
        host: crate::HostOptions,
    ) -> Result<Self, Error> {
        store_io_engine::Store::open_with_host(
            platform(opts.linux_tier)?,
            path_of(&path),
            opts,
            host,
        )
        .map(Self)
    }

    /// Opens an existing store for reading and recovery only: no write
    /// rights, and nothing on disk changes.
    ///
    /// # Errors
    ///
    /// `NotFound`, `Corruption`, `Io`.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_readonly_with(path, StoreOptions::default())
    }

    /// Opens an existing store for reading and recovery only, with
    /// explicit options (for example `linux_tier: LinuxTier::Sync`).
    ///
    /// # Errors
    ///
    /// As [`Self::open_readonly`].
    pub fn open_readonly_with(path: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, Error> {
        Self::open_readonly_with_host(path, opts, crate::HostOptions::default())
    }

    /// [`Self::open_readonly_with`], placed and registered as `host` asks
    /// (see [`Self::create_with_host`]; a read-only store runs no flush
    /// thread, so only its pool is placed).
    ///
    /// # Errors
    ///
    /// As [`Self::open_readonly`].
    pub fn open_readonly_with_host(
        path: impl AsRef<Path>,
        opts: StoreOptions,
        host: crate::HostOptions,
    ) -> Result<Self, Error> {
        store_io_engine::Store::open_readonly_with_host(
            platform(opts.linux_tier)?,
            path_of(&path),
            opts,
            host,
        )
        .map(Self)
    }

    /// The engine store underneath.
    #[must_use]
    pub fn engine(&self) -> &store_io_engine::Store<NativePlatform> {
        &self.0
    }
}

impl Deref for Store {
    type Target = store_io_engine::Store<NativePlatform>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<store_io_engine::Store<NativePlatform>> for Store {
    fn from(s: store_io_engine::Store<NativePlatform>) -> Self {
        Self(s)
    }
}

impl From<Store> for store_io_engine::Store<NativePlatform> {
    fn from(s: Store) -> Self {
        s.0
    }
}

/// A directory of small files, each replaced atomically and durably (see
/// [`store_io_engine::Directory`]).
///
/// ```no_run
/// use store_io::Directory;
///
/// let dir = Directory::open("data/meta", true)?;
/// dir.replace("CURRENT", b"MANIFEST-000042")?;
/// assert_eq!(dir.read("CURRENT")?, b"MANIFEST-000042");
/// # Ok::<(), store_io::Error>(())
/// ```
#[derive(Debug)]
pub struct Directory(store_io_engine::Directory<NativePlatform>);

impl Directory {
    /// Opens `path` (creating it if `create`), with default trust.
    ///
    /// # Errors
    ///
    /// `NotFound`, `Io`.
    pub fn open(path: impl AsRef<Path>, create: bool) -> Result<Self, Error> {
        Self::open_with(path, create, Trust::default())
    }

    /// Opens `path` with explicit trust inputs.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_with(path: impl AsRef<Path>, create: bool, trust: Trust) -> Result<Self, Error> {
        store_io_engine::Directory::open(platform(LinuxTier::Auto)?, path_of(&path), create, trust)
            .map(Self)
    }

    /// Opens `path` with explicit trust inputs and options (see
    /// [`store_io_engine::Directory::open_with_options`]).
    ///
    /// # Errors
    ///
    /// As [`Self::open`]; `NotWritten(InvalidOptions)` for an open budget
    /// of 0.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        create: bool,
        trust: Trust,
        opts: &crate::DirectoryOptions,
    ) -> Result<Self, Error> {
        store_io_engine::Directory::open_with_options(
            platform(LinuxTier::Auto)?,
            path_of(&path),
            create,
            trust,
            opts,
        )
        .map(Self)
    }

    /// The largest object a handle writes or reads by default (see
    /// [`Self::with_max_object`]): 16 MiB.
    pub const DEFAULT_MAX_OBJECT: u64 =
        store_io_engine::Directory::<NativePlatform>::DEFAULT_MAX_OBJECT;

    /// The handle with `max` as its largest object, written or read (see
    /// [`store_io_engine::Directory::with_max_object`]): a larger `replace`
    /// is refused before anything is written, and a larger file by `read`
    /// before anything is allocated.
    #[must_use]
    pub fn with_max_object(self, max: u64) -> Self {
        Self(self.0.with_max_object(max))
    }
}

impl Deref for Directory {
    type Target = store_io_engine::Directory<NativePlatform>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn io(op: Op, raw: OsError) -> Error {
    Error::Io {
        op,
        raw,
        ctx: ErrorContext::default(),
    }
}

/// Copies the store in `from` into a new store (container format 2) in
/// `to`, whose directory must hold no store: the way a format-1 store
/// moves to format 2, and the way to compact a format-2 one. The source is
/// opened read-only and never written; the copy is built under a temporary
/// name and renamed into place only when whole and durable, so after a
/// crash `to` holds nothing (run the copy again) or the whole copy.
///
/// ```no_run
/// use store_io::CopyOptions;
///
/// let r = store_io::copy_store("data/orders", "data/orders-2", CopyOptions::default())?;
/// println!("{} regions, {} bytes", r.regions, r.bytes);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::copy_store`], among them: `AlreadyExists` if `to`
/// holds a store; `Locked` while a writer holds `from` open or another
/// copy into `to` runs;
/// `NotWritten(NotReady | Frozen | TooLarge)` for a source it cannot copy
/// whole, before anything is created; `NotWritten(Misaligned)` if `to`'s
/// device needs larger blocks than the source's; `NotFound`, `Corruption`
/// or `Unsupported` opening the source; `UnsafeDevice`, `Unverified` (the
/// target's device refused: see `StoreOptions::trust`), `NoSpace`, `Io`;
/// `DurabilityUnknown` if the final rename or directory flush failed (the
/// copy may or may not be in place).
///
/// # Before you remove the source
///
/// `AlreadyExists` never means the copy is there: any file named
/// `store.sio` in `to` gives it. Do not delete that file. After it, and
/// after `DurabilityUnknown`, keep the source and copy again into another,
/// empty directory. After an `Ok`, open the target with [`Store::open`]
/// (which makes its name durable; a read-only open does not), compare the
/// two, and only then remove the source. The
/// [guide](https://github.com/jamesgober/store-io/blob/main/docs/GUIDE.md#14-stores-made-before-05),
/// section 14, has the comparison.
pub fn copy_store(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    opts: CopyOptions,
) -> Result<CopyReport, Error> {
    store_io_engine::copy_store(
        platform(opts.store.linux_tier)?,
        path_of(&from),
        path_of(&to),
        opts,
    )
}

/// Puts the copy in `copy_dir`, made by [`copy_store`] from the store in
/// `source_dir`, in the source's place, in one rename, only if neither
/// store changed since the copy was made (copy-and-swap, PLANNING R5.7).
/// The store under the source's name then has the copy's volume id.
/// `expect` (the copy's report, where the caller has it) must match the
/// copy's stamp; a copy with losses is swapped in only with
/// `accept_losses`. Run again after a crash or a failure, it finishes or
/// refuses. See the [guide](https://github.com/jamesgober/store-io/blob/main/docs/GUIDE.md).
///
/// # Errors
///
/// As [`store_io_engine::swap_into`]: `Locked` while a writer holds the
/// source or anyone holds the copy, or another swap or copy runs there;
/// `NotWritten(SourceChanged)` if either store changed (remove the copy
/// and its stamp, and copy again); `NotWritten(InvalidOptions)` for one
/// directory given twice;
/// `NotWritten(NoStamp)`, `NotWritten(LossyCopy)`; `Unsupported` for two
/// file systems; `DurabilityUnknown` if the rename or a directory sync
/// after it failed (run it again).
pub fn swap_into(
    copy_dir: impl AsRef<Path>,
    source_dir: impl AsRef<Path>,
    expect: Option<&CopyReport>,
    accept_losses: bool,
) -> Result<SwapReport, Error> {
    store_io_engine::swap_into(
        platform(StoreOptions::default().linux_tier)?,
        path_of(&copy_dir),
        path_of(&source_dir),
        expect,
        accept_losses,
    )
}

/// [`copy_store`], each region's data sharing the source's blocks where
/// `share` asks for it and the file system can (a reflink copy: Linux XFS
/// with reflink, btrfs; D-198). Fast and nearly free of space, but both
/// stores then share blocks: on XFS each one's next writable open runs it
/// at `FlushRequired` at most until
/// [`Store::unshare`](store_io_engine::Store::unshare), and the copy is no
/// protection against losing the source's media (its shared data is never
/// read). See [`store_io_engine::copy_store_shared`] for when blocks are
/// shared.
///
/// ```no_run
/// use store_io::{CopyOptions, ShareBlocks};
///
/// let r = store_io::copy_store_shared(
///     "data/orders",
///     "data/orders-snap",
///     CopyOptions::default(),
///     ShareBlocks::Prefer,
/// )?;
/// println!("{} of {} bytes shared", r.shared_bytes, r.copy.bytes);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`copy_store`] (read errors only for the regions written); with
/// [`ShareBlocks::Require`], `NotWritten(NotReady)` for a source whose
/// blocks cannot be shared and `Unsupported { what: Clone }` where the file
/// system or the target's place cannot share them; with either,
/// `Unsupported { what: Clone }` for a clone after the first that finds no
/// sharing, `NoSpace` or `Io` for a clone that failed.
pub fn copy_store_shared(
    from: impl AsRef<Path>,
    to: impl AsRef<Path>,
    opts: CopyOptions,
    share: ShareBlocks,
) -> Result<SharedCopy, Error> {
    store_io_engine::copy_store_shared(
        platform(opts.store.linux_tier)?,
        path_of(&from),
        path_of(&to),
        opts,
        share,
    )
}

/// A sink writing an export into the existing, empty directory `dir`: one
/// data file per region and a `regions.info` record, restorable only once
/// the export returned `Ok`.
///
/// ```no_run
/// let store = store_io::Store::open("data/orders")?;
/// let mut sink = store_io::file_sink("backup/orders", store_io::FileSinkOptions::default())?;
/// let report = store.export(&mut sink).map_err(|e| e.error)?;
/// assert!(report.complete);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::FileSink::create`]: `NotFound` if `dir` does not
/// exist, `NotWritten(InvalidOptions)` if it is not empty, `Io`.
pub fn file_sink(dir: impl AsRef<Path>, opts: FileSinkOptions) -> Result<FileSink, Error> {
    store_io_engine::FileSink::create(platform(opts.store.linux_tier)?, path_of(&dir), opts)
}

/// A source reading back the export a [`file_sink`] wrote into `dir`, for
/// [`import`]: every span of every data file checked against its CRC-32C
/// before its bytes are handed out.
///
/// # Errors
///
/// As [`store_io_engine::FileSource::open`]: `NotFound` if `dir` does not
/// exist, `Corruption` if it holds no `regions.info`, `Io`.
pub fn file_source(dir: impl AsRef<Path>, opts: FileSourceOptions) -> Result<FileSource, Error> {
    store_io_engine::FileSource::open(platform(opts.store.linux_tier)?, path_of(&dir), opts)
}

/// Imports an export into a new store in `to`, whose directory must hold
/// no store: built under a temporary name and renamed into place only when
/// whole and durable, so after a crash `to` holds nothing (import again) or
/// the whole store.
///
/// ```no_run
/// let mut source = store_io::file_source("backup/orders", Default::default())?;
/// let r = store_io::import(&mut source, "data/orders", store_io::ImportOptions::default())
///     .map_err(|e| e.error)?;
/// println!("{} regions, {} bytes", r.regions.len(), r.bytes);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::import`] (boxed, with how far it got).
/// `AlreadyExists` never means the import is there: any file named
/// `store.sio` in `to` gives it. Do not delete that file. After it, and
/// after `DurabilityUnknown`, keep what the import was made from and import
/// again into another, empty directory. [`copy_store`] says how to check a
/// store before its source is removed.
pub fn import(
    source: &mut dyn ImportSource,
    to: impl AsRef<Path>,
    opts: ImportOptions,
) -> Result<ImportReport, Box<ImportError>> {
    let p = platform(opts.store.linux_tier)
        .map_err(|error| Box::new(ImportError::from_error(error)))?;
    store_io_engine::import(p, path_of(&to), source, opts)
}

/// A sink restoring an export straight into a new store in `to`, whose
/// directory must hold no store (its copy lock held until the sink drops):
/// each region rebuilt as [`import`] rebuilds it, the store renamed into
/// place only once the export returned `Ok`, so after a crash `to` holds
/// nothing or the whole store.
///
/// ```no_run
/// let store = store_io::Store::open("data/orders")?;
/// let mut sink = store_io::store_sink("replica/orders", store_io::StoreSinkOptions::default())?;
/// let report = store.export(&mut sink).map_err(|e| e.error)?;
/// assert!(report.complete && sink.is_complete());
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// As [`store_io_engine::StoreSink::create`]: `AlreadyExists` if a store
/// is in `to`, `Locked` while another copy, import or sink into it runs,
/// `Io`. After an export into it that ended `AlreadyExists` or
/// `DurabilityUnknown`, as for [`copy_store`]: the store is not proved to
/// be there; export again into another, empty directory.
pub fn store_sink(to: impl AsRef<Path>, opts: StoreSinkOptions) -> Result<StoreSink, Error> {
    store_io_engine::StoreSink::create(platform(opts.store.linux_tier)?, path_of(&to), opts)
}

/// Probes the device under the existing directory `dir`: the evidence
/// store-io reads and the durability class it would decide with default
/// trust. Creates, probes and removes a small temporary file there.
///
/// ```no_run
/// let p = store_io::probe("data")?;
/// println!("{:?}: {:?}", p.decision.class, p.decision.reasons);
/// # Ok::<(), store_io::Error>(())
/// ```
///
/// # Errors
///
/// `NotFound`, `Io`.
pub fn probe(dir: impl AsRef<Path>) -> Result<Probe, Error> {
    let p = NativePlatform::new();
    let d = p.open_dir(path_of(&dir), false).map_err(|raw| {
        if store_io_core::errno::is_not_found(raw) {
            Error::NotFound { what: Named::Store }
        } else {
            io(Op::Open, raw)
        }
    })?;
    // Unique per call (process, a counter and a random part, for processes
    // in different PID namespaces sharing a directory), so concurrent
    // probes of one directory never share, or remove, each other's file.
    static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let salt = {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(n);
        h.finish()
    };
    let unique = format!(".store-io-probe-{}-{n}-{salt:016x}", std::process::id());
    let name = FileName::new(&unique).map_err(|_| Error::NotWritten {
        cause: NotWrittenCause::InvalidName,
        ctx: ErrorContext::default(),
    })?;
    let file = p
        .create_file(&d, &name)
        .map_err(|raw| io(Op::Create, raw))?;
    let evidence = p
        .allocate(&file, 4096)
        .and_then(|()| p.probe(&d, &file))
        .map_err(|raw| io(Op::Probe, raw));
    drop(file);
    let _removed = p.unlink(&d, &name);
    let evidence = evidence?;
    let decision = decide(&evidence, &Trust::default());
    Ok(Probe { evidence, decision })
}
