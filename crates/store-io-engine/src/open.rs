//! Opening a store: finding the volume record, reading the region table,
//! verifying every region against its header, and assembling the handle.

use std::path::Path;
use std::sync::{Arc, Mutex};

use store_io_buf::BufPool;
use store_io_core::decide::decide;
use store_io_core::error::{Error, ErrorContext, Named, NotWrittenCause, Op, OsError};
use store_io_core::evidence::{Evidence, FsKind, SharedExtents, Tri};
use store_io_core::id::{Generation, RegionId, VolumeId};
use store_io_core::observe::Observer;
use store_io_format::meta::{
    RegionKind, RegionMeta, RegionState, TableEntry, VolumeMeta, decode_table,
};
use store_io_format::pair::Winner;
use store_io_platform::{FileMode, FileName, IoOp, Platform, Queue, QueueConfig};

use crate::NumaReport;
use crate::domain::Domain;
use crate::exec::{Lane, QueueSet, Ran, run};
use crate::footing::Footing;
use crate::frontier::AppendFrontier;
use crate::gate::Gate;
use crate::layout::Layout;
use crate::slots::{PairRead, read_pair};
use crate::space::Accounting;
use crate::store::*;
use crate::swap::{forget_swap, no_store_in};
use crate::v2::read_retried;

impl<P: Platform> Store<P>
where
    P::Queue: Send,
{
    /// Opens an existing store for reading and writing.
    ///
    /// Takes the ownership lock, makes a dead owner's completed writes
    /// durable (one full flush), reads the metadata, verifies every ready
    /// region, and bumps the owner generation. Modifies no caller bytes.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`], [`Error::Locked`] (another handle, in this or
    /// another process, holds the store), `NotWritten(SwapUnfinished)` where
    /// a crash cut a [`swap_into`](crate::swap_into) short, refusal errors,
    /// [`Error::Corruption`] for unreadable or foreign metadata,
    /// [`Error::Unsupported`] (`FormatVersion`) for a newer format and for
    /// a format-1 store (read-only in 0.5: open it with
    /// [`Store::open_readonly`], or copy it to format 2 with
    /// [`copy_store`](crate::copy_store)) before anything is written,
    /// [`Error::DurabilityUnknown`] when a dead owner's writes may not be
    /// durable: the drain's flush failed, or the probe did (on macOS its
    /// flush check is a flush; elsewhere it reads, and fails only on an I/O
    /// error), or the directory flush did (`op: SyncDir`; the container's
    /// name may not be durable), [`Error::Unsupported`] (`DirectoryFlush`)
    /// on a file system that cannot flush a directory, before anything is
    /// written,
    /// [`Error::Io`] (`Io(Lock)` on a file system that cannot lock),
    /// `NotWritten(InvalidOptions)` for pacing options out of range
    /// ([`StoreOptions::background_io`] and the fields after it).
    pub fn open(platform: P, path: &Path, opts: StoreOptions) -> Result<Self, Error> {
        crate::store::check_pacing(&opts)?;
        Self::open_inner(platform, path, opts, false)
    }

    /// Opens an existing store read-only: no write rights, nothing modified,
    /// no refusal on unsafe or unverified devices (reading is always allowed).
    ///
    /// # Errors
    ///
    /// As [`Store::open`], without the refusal errors.
    pub fn open_readonly(platform: P, path: &Path, opts: StoreOptions) -> Result<Self, Error> {
        crate::store::check_pacing(&opts)?;
        Self::open_inner(platform, path, opts, true)
    }

    fn open_inner(
        platform: P,
        path: &Path,
        opts: StoreOptions,
        read_only: bool,
    ) -> Result<Self, Error> {
        let dir = platform
            .open_dir(path, false)
            .map(Arc::new)
            .map_err(|e| not_found_or(Op::Open, e, Named::Store))?;
        let name = container_name()?;
        // A read-only open needs no write rights (a read-only mount, a
        // backup copy): one read-only handle and the shared lock, which
        // other readers may hold too and which excludes the writer (D-092).
        let mode = if read_only {
            FileMode::ReadOnly
        } else {
            FileMode::ReadWrite
        };
        let (file, lock) = locked_container(&platform, &dir, &name, mode, read_only)?;
        // A writable open's probe may flush (the macOS flush check): its
        // failure leaves a dead owner's writes unknown, as the drain's below
        // does. A reader's probe never flushes.
        let looked = crate::health::sleep_now(&platform);
        let mut evidence = platform.probe(&dir, &file).map_err(|e| {
            if read_only {
                io(Op::Probe, e)
            } else {
                Error::DurabilityUnknown {
                    op: Op::Probe,
                    raw: Some(e),
                    ctx: ErrorContext::default(),
                }
            }
        })?;
        let container_len = platform.size(&file).map_err(|e| io(Op::Open, e))?;
        let mut decision = decide(&evidence, &opts.trust);
        let mut shared_bytes = None;
        if !read_only {
            refuse(&decision)?;
            refuse_synced(&evidence, &opts.trust, false)?;
            // Whether the container shares blocks (D-198), asked only of a
            // store that opens: sharing lowers a class to `FlushRequired`
            // at most and never refuses an open (core's decide tests).
            (evidence.fs.shared, shared_bytes) =
                container_sharing(&platform, &file, &evidence, container_len);
            decision = decide(&evidence, &opts.trust);
            // Drain a dead owner's completed-but-unflushed writes before
            // reading any slot (a later write to the other slot could
            // otherwise lose both copies at the next power cut).
            platform
                .flush_all(&file)
                .map_err(|e| Error::DurabilityUnknown {
                    op: Op::FlushAll,
                    raw: Some(e),
                    ctx: ErrorContext::default(),
                })?;
            forget_swap(&platform, &dir, &file);
            // The container's own name, before any write: a copy (and, from
            // v0.6, an import or a swap) that renamed it into place and
            // stopped before its directory flush leaves a name a power cut
            // can take back, and with it every write this owner
            // acknowledges. A directory that cannot be flushed cannot hold a
            // writable store (as `Directory`'s changes refuse there).
            platform.sync_dir(&dir).map_err(|e| {
                if store_io_core::errno::is_unsupported(e) {
                    Error::unsupported(store_io_core::error::Capability::DirectoryFlush)
                } else {
                    Error::DurabilityUnknown {
                        op: Op::SyncDir,
                        raw: Some(e),
                        ctx: ErrorContext::default(),
                    }
                }
            })?;
        }
        let policy = policy_of(&decision);
        let lanes = if read_only || !policy.flush {
            1
        } else {
            flush_slots(&platform, &opts)
        };
        let queues = make_queues(&platform, &opts, lanes)?;
        // Geometry is in the volume record; the record's own location depends
        // on it, so try every legal block size.
        let boot_pool = make_pool(&evidence, &Layout::v1(16, 16), &opts, false)?;
        let (volume, layout, found, volume_pair) = {
            let mut q = queues.get(0);
            find_volume(&mut q, &file, &boot_pool)?
        };
        let pool = make_pool(&evidence, &layout, &opts, true)?;
        let vmeta = match found {
            // Format 1 is read-only from 0.5 (D-112, D-116): refused before
            // any write (nothing above wrote).
            Found::V1(_) if !read_only => {
                return Err(Error::unsupported(
                    store_io_core::error::Capability::FormatVersion,
                ));
            }
            Found::V1(vm) => vm,
            Found::V2(vm) => {
                let opened = {
                    let mut q = queues.get(0);
                    crate::v2::open_metadata::<P>(
                        &file,
                        &mut q,
                        &pool,
                        &layout,
                        volume,
                        vm,
                        volume_pair,
                        container_len,
                        read_only,
                        &crate::health::Rests::on(policy),
                        opts.append_window,
                        &mut || {
                            let cfg = QueueConfig::default()
                                .with_depth(opts.queue_depth.max(1))
                                .with_parallel(true)
                                .with_pool_threads(opts.submit_pool_threads);
                            platform.queue(cfg).ok().map(|q| (q, cfg.depth as usize))
                        },
                    )?
                };
                #[allow(deprecated)] // `adjusted`, until 1.0
                let report = StoreReport {
                    adjusted: crate::report::adjusted(&opts, false),
                    // Before `evidence` moves in.
                    numa: NumaReport::new(opts.numa, &evidence, pool.binding()),
                    evidence,
                    decision,
                    block_size: layout.block(),
                    table_capacity: layout.pages as usize
                        * usize::from(store_io_format::meta2::entries_per_page(layout.log2_table)),
                    volume,
                    owner_generation: opened.owner_generation,
                    read_only: opened.read_only,
                    io: platform.io_path(),
                    unavailable: opened.unavailable,
                    format: store_io_format::slot::FORMAT_2,
                    metadata: opened.report,
                    flushes_in_flight: 1,
                    shared_bytes,
                };
                return Ok(Self::assemble(
                    platform,
                    dir,
                    file,
                    lock,
                    volume,
                    layout,
                    (policy, looked),
                    pool,
                    queues,
                    opened.meta,
                    opened.regions,
                    report,
                    opened.read_only,
                    opened.owner_generation,
                    opts,
                    opened.found_seq,
                    None,
                )
                .with_flush_placement());
            }
        };
        let tat = pair_table(volume, &layout);
        let mut q = queues.get(0);
        // A read that failed is made again: the copy it was of may be the
        // newest, and nothing in this format says that an older one is served.
        let mut retried_reads = 0;
        let table_pair = read_retried(&mut q, &file, &pool, &tat, &mut retried_reads)?;
        let table_bytes = winner_payload(&table_pair)?;
        let table = decode_table(&table_bytes, layout.block()).map_err(|_| corrupt())?;
        let next_region_id = table.next_region_id;
        let entries: Vec<TableEntry> = table.iter().collect();
        let mut regions = Vec::new();
        // A region that fails any check below is reported, with the reason,
        // and never used as ready (D-090).
        let mut unavailable = Vec::new();
        for e in entries.iter().filter(|e| e.state == RegionState::Ready) {
            let mut skip = |reason| {
                unavailable.push(UnavailableRegion {
                    name: e.name.as_str().to_owned(),
                    id: RegionId::from_raw(u64::from(e.region_id)),
                    kind: e.kind,
                    reason,
                });
            };
            let end = layout
                .extent(e.data_size)
                .and_then(|l| e.offset.checked_add(l))
                .ok_or_else(corrupt)?;
            if end > container_len {
                // The table names space the container does not hold.
                skip(Unavailable::ContainerShort {
                    needed: end,
                    actual: container_len,
                });
                continue;
            }
            let at = pair_region(volume, &layout, e);
            let header = read_retried(&mut q, &file, &pool, &at, &mut retried_reads)?;
            let (Some(bytes), Some((_, info))) =
                (header.payload.clone(), header.report.winner_info())
            else {
                skip(Unavailable::HeaderUnreadable);
                continue;
            };
            let Ok(rm) = RegionMeta::decode(&bytes) else {
                skip(Unavailable::HeaderInvalid);
                continue;
            };
            if rm.region_id != e.region_id || rm.kind != e.kind {
                skip(Unavailable::HeaderMismatch);
                continue;
            }
            if rm.state != RegionState::Ready {
                skip(Unavailable::HeaderReleased);
                continue;
            }
            let Some(generation) = Generation::from_raw(info.generation) else {
                skip(Unavailable::HeaderInvalid);
                continue;
            };
            let frontier = (e.kind == RegionKind::Append).then(|| {
                AppendFrontier::new(
                    0,
                    e.data_size,
                    u32::from(layout.log2_block),
                    crate::frontier::ring_for(
                        opts.append_window,
                        e.data_size,
                        u32::from(layout.log2_block),
                    ),
                )
            });
            let maybe_older = header.doubt().any();
            regions.push(Arc::new(LiveRegion {
                id: RegionId::from_raw(u64::from(e.region_id)),
                name: e.name,
                kind: e.kind,
                generation,
                map: crate::regionmap::RegionMap::single(
                    e.offset + 2 * layout.block(),
                    e.data_size,
                ),
                header_at: [e.offset, e.offset + layout.block()],
                header: Mutex::new(header),
                footing: Footing::new(maybe_older, false),
                frontier,
                force_sync: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                read_only: std::sync::atomic::AtomicBool::new(false),
                superseded: false,
                foreign: false,
                ext: std::sync::OnceLock::new(),
                gate: Gate::new(),
            }));
        }
        drop(q);
        let meta = Meta {
            volume: vmeta,
            volume_pair,
            table_pair,
            next_region_id,
            entries,
            container_len,
            v2: None,
            unavailable: Vec::new(),
            repairs: Vec::new(),
        };
        // Format 1 opens for reading only (a writable open was refused
        // above): no owner generation is taken, nothing is written.
        debug_assert!(read_only, "a writable format-1 open was refused");
        let owner_generation = 0;
        #[allow(deprecated)] // `adjusted`, until 1.0
        let report = StoreReport {
            adjusted: crate::report::adjusted(&opts, false),
            // Before `evidence` moves in.
            numa: NumaReport::new(opts.numa, &evidence, pool.binding()),
            evidence,
            decision,
            block_size: layout.block(),
            table_capacity: layout.table_capacity(),
            volume,
            owner_generation,
            read_only,
            io: platform.io_path(),
            unavailable,
            format: store_io_format::slot::FORMAT_1,
            metadata: MetadataReport {
                retried_reads,
                ..MetadataReport::default()
            },
            flushes_in_flight: 1,
            shared_bytes,
        };
        Ok(Self::assemble(
            platform,
            dir,
            file,
            lock,
            volume,
            layout,
            (policy, looked),
            pool,
            queues,
            meta,
            regions,
            report,
            read_only,
            owner_generation,
            opts,
            // Format 1, read-only: nothing is recorded.
            None,
            None,
        )
        .with_flush_placement())
    }

    /// Starts the flush thread now when the store is asked to place it
    /// (PLANNING R5.11) and runs one, so it has placed itself before
    /// create or open returns. Nothing is recorded when no thread starts:
    /// the report reads `NoThread` until one does, and a thread started
    /// later (on a first flush) places itself and records that then.
    pub(crate) fn with_flush_placement(self) -> Self {
        if self.inner.report.numa.thread_node().is_some()
            && !self.inner.read_only
            && self.inner.policy.flush
        {
            let _started = self.flusher();
        }
        self
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble(
        platform: P,
        dir: Arc<P::Dir>,
        file: P::File,
        lock: P::Lock,
        volume: VolumeId,
        layout: Layout,
        // The class's policy, and when its evidence was read
        // (`health::sleep_now`).
        (policy, looked): (Policy, u64),
        pool: BufPool,
        mut queues: QueueSet<P::Queue>,
        meta: Meta,
        regions: Vec<Arc<LiveRegion>>,
        report: StoreReport,
        read_only: bool,
        owner_generation: u64,
        opts: StoreOptions,
        found_seq: Option<u64>,
        joined: Option<crate::pace::Joined>,
    ) -> Self {
        let acct = match meta.v2.as_deref() {
            Some(v2) => Accounting::from_usage(&v2.usage),
            None => Accounting::from_entries(&meta.entries, layout.block()),
        };
        // Every flush lane past the first needs a handle of its own. A store
        // that flushes nothing (read-only: asked for, or found so by a
        // format-2 open after its queues were made; or on a device that
        // needs no flush) opens none, and a lane whose handle could not be
        // made is closed.
        let lanes = if read_only || !policy.flush {
            1
        } else {
            queues.flush_lanes()
        };
        let flush_files = flush_handles(&platform, &file, lanes);
        queues.keep_flush_lanes(1 + flush_files.len());
        // A platform that performs inline writes a piece that fits from a
        // direct write slot's own buffer (D-185): 16 KiB, or the
        // pool's smallest buffer if that is larger. Slots that could not be
        // mapped leave every write to the lanes, as on any other platform.
        if queues.is_direct() && !read_only {
            let size = WRITE_SLOT.max(pool.min_len());
            if let Ok(slots) = pool.slots(queues.write_slots(), size) {
                queues.lend_slots(slots);
            }
        }
        let mut report = report;
        report.flushes_in_flight = 1 + flush_files.len() as u8;
        let mut meta = meta;
        meta.unavailable = report.unavailable.clone();
        let frozen = std::sync::atomic::AtomicBool::new(report.metadata.frozen);
        let block = layout.block() as usize;
        let ordinary = crate::store::io_max(&opts).max(pool.min_len());
        let chunk = (ordinary / block * block).max(block);
        let epoch = EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Its receipts are known as this file's, and an open of the file
        // this process did not see fences off earlier ones (`after.rs`). A
        // file whose identity cannot be read is not recorded: its earlier
        // opens' receipts are then refused, never wrongly accepted.
        if !read_only {
            if let Ok(id) = platform.file_identity(&file) {
                crate::frontier::note_open(volume, id, epoch, found_seq);
            }
        }
        // Every store, read-only included, joins its device's group (R5.4);
        // a created one joined before its metadata was written.
        let (qos, pace) = match joined {
            Some(j) => (j.qos, j.pace),
            None => (
                crate::store::join_group(&platform, &report.evidence, &opts, layout.block()),
                None,
            ),
        };
        let health = (!read_only
            && policy.class == store_io_core::class::DurabilityClass::PowerSafe)
            .then(|| {
                crate::health::Health::new(
                    &platform,
                    (&dir, &file),
                    &report.evidence,
                    &opts.trust,
                    policy,
                    looked,
                )
            });
        Self {
            inner: Arc::new(Inner {
                health,
                domain: Domain::with_slots(1 + flush_files.len())
                    .with_activity(Arc::clone(&qos), platform.clock(), pace)
                    .with_coarse_clock(platform.coarse_clock()),
                qos,
                flush_files: flush_files.into_boxed_slice(),
                platform,
                dir,
                file,
                _lock: lock,
                volume,
                layout,
                policy,
                pool,
                queues,
                meta: Mutex::new(meta),
                regions: Mutex::new(regions),
                report,
                frozen,
                read_only,
                owner_generation,
                opts,
                ordinary,
                chunk,
                acct: Mutex::new(acct),
                epoch,
                observer: Observer::new(),
                seen: Mutex::new(crate::stats::Seen::default()),
                submitters: Mutex::new(crate::stats::Submitters::default()),
                closed: std::sync::atomic::AtomicBool::new(false),
                flusher: std::sync::OnceLock::new(),
            }),
        }
    }
}

/// Opens the container `name` in `dir` and takes its ownership lock (shared
/// for a reader, exclusive for a writer).
///
/// A writer then checks that the path still names the file it locked: a
/// swap (`swap_into`, PLANNING R5.7) renames another container over the path,
/// and a writer that opened the old file just before the rename would
/// otherwise own a file no path names, and acknowledge writes no later open
/// can see. On a mismatch the open is retried once, onto the file the path
/// names now; a second mismatch is `Locked` (the path is being swapped
/// again). A reader of the old file keeps reading what it opened, as every
/// reader of a swapped store does.
pub(crate) fn locked_container<P: Platform>(
    platform: &P,
    dir: &P::Dir,
    name: &FileName,
    mode: FileMode,
    read_only: bool,
) -> Result<(P::File, P::Lock), Error> {
    for _ in 0..2 {
        let file = platform.open_file(dir, name, mode).map_err(|e| {
            match not_found_or(Op::Open, e, Named::Store) {
                Error::NotFound { .. } => no_store_in(platform, dir),
                e => e,
            }
        })?;
        let lock = if read_only {
            platform.lock_shared(&file)
        } else {
            platform.lock_exclusive(&file)
        }
        .map_err(|raw| {
            // Another owner holds it; anything else (a file system that
            // cannot lock) is a plain failure, not "locked".
            if store_io_core::errno::is_lock_held(raw) {
                Error::Locked
            } else {
                io(Op::Lock, raw)
            }
        })?;
        if read_only {
            return Ok((file, lock));
        }
        let locked = platform.file_identity(&file).map_err(|e| io(Op::Open, e))?;
        // The path naming nothing now is a swap mid-rename as well.
        match platform.path_identity(dir, name) {
            Ok(now) if now == locked => return Ok((file, lock)),
            Ok(_) => {}
            Err(e) if store_io_core::errno::is_not_found(e) => {}
            Err(e) => return Err(io(Op::Open, e)),
        }
    }
    Err(Error::Locked)
}

/// Handles for flush slots 1.. (D-124): the container itself reopened
/// (`Platform::reopen`), once per slot past the first, each its own open
/// file description (so each flush reports its own failures; the ownership
/// lock stays on slot 0's, and closing these never releases it). Best
/// effort: a handle that cannot be made leaves fewer slots, which the report
/// states.
fn flush_handles<P: Platform>(platform: &P, file: &P::File, lanes: usize) -> Vec<P::File> {
    (1..lanes).map_while(|_| platform.reopen(file)).collect()
}

/// The volume record found, by format.
pub(crate) enum Found {
    V1(VolumeMeta),
    V2(store_io_format::meta2::VolumeMeta2),
}

/// Finds the volume record by trying every legal block size; the slot's
/// `format_major` says which format to read it as.
pub(crate) fn find_volume<Q: Queue>(
    q: &mut Lane<Q>,
    file: &Q::File,
    pool: &BufPool,
) -> Result<(VolumeId, Layout, Found, PairRead), Error> {
    // Read the first slot header at the smallest size to learn the volume id;
    // either copy may be damaged, so try both locations per size.
    let mut media_error = false;
    for log2 in crate::layout::MIN_LOG2_BLOCK..=crate::layout::MAX_LOG2_BLOCK {
        let size = 1u64 << log2;
        for probe_at in [0, size] {
            // The boot pool, which has no large buffers.
            let buf = pool.take(4096).map_err(|_| Error::NotWritten {
                cause: NotWrittenCause::PoolExhausted,
                ctx: ErrorContext::default(),
            })?;
            // Only an unreadable location (a media error, a short read, the
            // end of the file) moves on to the next candidate. Any other
            // failure is returned: treating it as "no volume here" would
            // report a healthy store as corrupt (found by review).
            let io = |raw| Error::Io {
                op: Op::Read,
                raw,
                ctx: ErrorContext::default(),
            };
            let (got, result) = match run(
                q,
                IoOp::Read {
                    file,
                    offset: probe_at,
                    buf,
                },
            ) {
                Ok(Ran::Done { buf, result }) => (buf, result),
                // A failed wait says nothing about this candidate: stop.
                Ok(Ran::Abandoned(raw)) | Err((_, Some(raw))) => return Err(io(raw)),
                Err((_, None)) => {
                    return Err(Error::NotWritten {
                        cause: NotWrittenCause::QueueFull,
                        ctx: ErrorContext::default(),
                    });
                }
            };
            match result {
                Err(raw) if !crate::slots::unreadable(raw) => return Err(io(raw)),
                Ok(4096) => {}
                Err(raw) => {
                    media_error |= store_io_core::errno::is_media_error(raw);
                    continue;
                }
                Ok(_) => continue,
            }
            let Some(b) = got else { continue };
            if b.as_slice()[..8] != store_io_format::slot::MAGIC {
                continue;
            }
            let mut uuid = [0u8; 16];
            uuid.copy_from_slice(&b.as_slice()[32..48]);
            if b.as_slice()[78] != log2 {
                continue;
            }
            // The format comes only from a header whose CRC verifies (spec
            // §2): a bit flip there must not decide how the pair is read.
            if !header_verifies(b.as_slice()) {
                continue;
            }
            let format = u16::from_le_bytes([b.as_slice()[14], b.as_slice()[15]]);
            let v2 = format == store_io_format::slot::FORMAT_2;
            let layout0 = Layout {
                format: if v2 {
                    format
                } else {
                    store_io_format::slot::FORMAT_1
                },
                ..Layout::v1(log2, log2)
            };
            let at = pair_volume(VolumeId::from_bytes(uuid), &layout0);
            let pair = read_pair(q, file, pool, &at)?;
            media_error |= pair.media_error;
            let bytes = match winner_payload(&pair) {
                Ok(b) => b,
                Err(e @ Error::Unsupported { .. }) => return Err(e),
                Err(_) => continue,
            };
            // A longer record, or a feature this version does not know, is a
            // newer format: refused as unsupported (and never rewritten),
            // not reported as corruption.
            let newer = Error::unsupported(store_io_core::error::Capability::FormatVersion);
            if v2 {
                let vm = crate::v2::decode_volume(&bytes)?;
                if vm.base.log2_block_size != log2 {
                    continue;
                }
                let layout = Layout {
                    log2_block: log2,
                    log2_table: vm.base.log2_table_slot_size,
                    format,
                    pages: vm.table_pages,
                };
                return Ok((VolumeId::from_bytes(uuid), layout, Found::V2(vm), pair));
            }
            if bytes.len() > store_io_format::meta::VOLUME_META_LEN {
                return Err(newer);
            }
            let vm = VolumeMeta::decode(&bytes).map_err(|e| match e {
                store_io_format::meta::MetaError::Field("features") => newer,
                _ => corrupt(),
            })?;
            if vm.log2_block_size != log2 {
                continue;
            }
            let layout = Layout::v1(log2, vm.log2_table_slot_size);
            if vm.table_offset != layout.table_slots().0 {
                return Err(corrupt());
            }
            return Ok((VolumeId::from_bytes(uuid), layout, Found::V1(vm), pair));
        }
    }
    // No volume record found. If a read failed on the media on the way (a
    // probe or a slot of a candidate pair), that is the answer: it may be
    // transient, and "corrupt" would invite a caller to recreate the store
    // over its data. A media error at a candidate that was never the record
    // also ends here; erring toward "do not recreate" is deliberate.
    Err(Error::Corruption {
        kind: if media_error {
            store_io_core::error::CorruptionKind::MediaError
        } else {
            store_io_core::error::CorruptionKind::HeaderCrc
        },
        ctx: ErrorContext::default(),
    })
}

/// Source of [`Inner::epoch`].
static EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Whether a writable open's container shares blocks with another file
/// (D-198), and how many bytes where the platform counts them. Asked only
/// where the file system can share blocks and does not copy on write
/// anyway (there an overwrite may allocate already, and the class says
/// so). An extent map that cannot be read whole, or an error reading it,
/// is `Unknown`, never "none shared", and never fails the open.
pub(crate) fn container_sharing<P: Platform>(
    platform: &P,
    file: &P::File,
    ev: &Evidence,
    len: u64,
) -> (SharedExtents, Option<u64>) {
    if ev.fs.cow == Tri::Yes || !may_share_blocks(ev.fs.kind) {
        return (SharedExtents::NotAsked, None);
    }
    let Ok(state) = platform.range_state(file, 0, len) else {
        return (SharedExtents::Unknown, None);
    };
    match state.shared {
        Tri::No => (SharedExtents::No, Some(0)),
        Tri::Yes => (SharedExtents::Yes, state.shared_bytes),
        Tri::Unknown => (SharedExtents::Unknown, None),
    }
}

/// Whether a file system of this kind may share a file's blocks with
/// another's (reflink, block cloning). The kinds that never do are listed;
/// any other, a new one or one not recognised included, is asked.
pub(crate) fn may_share_blocks(kind: FsKind) -> bool {
    !matches!(
        kind,
        FsKind::Raw
            | FsKind::Ext4
            | FsKind::Ntfs
            | FsKind::Ntfs3
            | FsKind::Hfs
            | FsKind::F2fs
            | FsKind::Tmpfs
            | FsKind::Fat
    )
}

pub(crate) fn not_found_or(op: Op, raw: OsError, what: Named) -> Error {
    if store_io_core::errno::is_not_found(raw) {
        Error::not_found(what)
    } else {
        io(op, raw)
    }
}

pub(crate) fn winner_payload(p: &PairRead) -> Result<Vec<u8>, Error> {
    match p.report.winner {
        Winner::Confirmed(_) | Winner::Unconfirmed(_) => p.payload.clone().ok_or_else(corrupt),
        Winner::Refused => Err(Error::unsupported(
            store_io_core::error::Capability::FormatVersion,
        )),
        Winner::Fork => Err(Error::Corruption {
            kind: store_io_core::error::CorruptionKind::Fork,
            ctx: ErrorContext::default(),
        }),
        // No version left, and a slot was lost to a media error: report that
        // (it may be transient) rather than corruption, which would invite a
        // caller to recreate the store over its data.
        Winner::Lost if p.media_error => Err(Error::Corruption {
            kind: store_io_core::error::CorruptionKind::MediaError,
            ctx: ErrorContext::default(),
        }),
        Winner::Empty | Winner::Lost => Err(Error::Corruption {
            kind: store_io_core::error::CorruptionKind::HeaderCrc,
            ctx: ErrorContext::default(),
        }),
    }
}

/// Whether the slot header at the start of `b` carries a header CRC that
/// verifies. A header longer than `b` (format 1 allows one; format 2's is
/// exactly 128 bytes) is not judged here: true, unless it claims format 2.
fn header_verifies(b: &[u8]) -> bool {
    let len = usize::from(u16::from_le_bytes([b[12], b[13]]));
    if len > b.len() {
        return u16::from_le_bytes([b[14], b[15]]) != store_io_format::slot::FORMAT_2;
    }
    let Some(h) = b.get(..len.max(store_io_format::slot::HEADER_LEN)) else {
        return false;
    };
    let stored = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
    let mut h = h.to_vec();
    h[8..12].fill(0);
    store_io_format::crc32c::crc32c(&h) == stored
}

/// A direct write slot's buffer (V6i): pieces up to a 16 KiB page, the
/// common database page and log block sizes, need no pool buffer.
const WRITE_SLOT: usize = 16 << 10;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::Path;

    use store_io_sim::{CrashMode, SimConfig, SimPlatform};

    use super::*;

    /// A simulator that shares blocks, a 1 MiB file cloned whole into
    /// another, and the file's probe evidence.
    fn shared_file() -> (SimPlatform, <SimPlatform as Platform>::File, Evidence) {
        let p = SimPlatform::new(SimConfig::power_safe(9));
        p.with_world(|w| w.set_shared_blocks(true));
        let d = p.open_dir(Path::new("/s"), true).unwrap();
        let f = p.create_file(&d, &FileName::new("a").unwrap()).unwrap();
        let g = p.create_file(&d, &FileName::new("b").unwrap()).unwrap();
        p.allocate(&f, 1 << 20).unwrap();
        p.allocate(&g, 1 << 20).unwrap();
        p.clone_range(&f, 0, &g, 0, 1 << 20).unwrap().unwrap();
        let ev = p.probe(&d, &f).unwrap();
        (p, f, ev)
    }

    #[test]
    fn test_sharing_is_asked_only_where_blocks_may_be_shared_and_not_copied_anyway() {
        let (p, f, ev) = shared_file();
        assert_eq!(
            container_sharing(&p, &f, &ev, 1 << 20),
            (SharedExtents::Yes, Some(1 << 20))
        );
        let mut cow = ev.clone();
        cow.fs.cow = Tri::Yes;
        assert_eq!(
            container_sharing(&p, &f, &cow, 1 << 20),
            (SharedExtents::NotAsked, None)
        );
        // Copy on write not known: asked.
        let mut unknown = ev.clone();
        unknown.fs.cow = Tri::Unknown;
        assert_eq!(
            container_sharing(&p, &f, &unknown, 1 << 20).0,
            SharedExtents::Yes
        );
        for kind in [
            FsKind::Raw,
            FsKind::Ext4,
            FsKind::Ntfs,
            FsKind::Ntfs3,
            FsKind::Hfs,
            FsKind::F2fs,
            FsKind::Tmpfs,
            FsKind::Fat,
        ] {
            assert!(!may_share_blocks(kind), "{kind:?}");
            let mut never = ev.clone();
            never.fs.kind = kind;
            assert_eq!(
                container_sharing(&p, &f, &never, 1 << 20),
                (SharedExtents::NotAsked, None),
                "{kind:?}"
            );
        }
        for kind in [
            FsKind::Xfs,
            FsKind::Refs,
            FsKind::Apfs,
            FsKind::Btrfs,
            FsKind::Zfs,
            FsKind::Bcachefs,
            FsKind::Fuse,
            FsKind::Network,
            FsKind::Overlay,
            FsKind::Passthrough,
            FsKind::Sim,
            FsKind::Other,
        ] {
            assert!(may_share_blocks(kind), "{kind:?}");
        }
    }

    #[test]
    fn test_an_unreadable_or_failing_extent_map_is_unknown() {
        let (p, f, ev) = shared_file();
        p.with_world(|w| w.set_shared_map_unreadable(true));
        assert_eq!(
            container_sharing(&p, &f, &ev, 1 << 20),
            (SharedExtents::Unknown, None)
        );
        p.with_world(|w| w.set_shared_map_unreadable(false));
        // A handle a crash left invalid: the read fails, never "none".
        p.with_world(|w| w.crash(&CrashMode::LoseAll));
        assert!(p.range_state(&f, 0, 1 << 20).is_err());
        assert_eq!(
            container_sharing(&p, &f, &ev, 1 << 20),
            (SharedExtents::Unknown, None)
        );
    }

    #[test]
    fn test_nothing_shared_is_none_with_a_count_of_zero() {
        let p = SimPlatform::new(SimConfig::power_safe(10));
        p.with_world(|w| w.set_shared_blocks(true));
        let d = p.open_dir(Path::new("/s"), true).unwrap();
        let f = p.create_file(&d, &FileName::new("a").unwrap()).unwrap();
        p.allocate(&f, 1 << 20).unwrap();
        let ev = p.probe(&d, &f).unwrap();
        assert_eq!(
            container_sharing(&p, &f, &ev, 1 << 20),
            (SharedExtents::No, Some(0))
        );
    }
}
