//! Write-combining append regions (R5.8): many small appends copied into one
//! block-aligned tail in memory and written together, so a thousand 64-byte
//! records and one sync cost sixteen 4 KiB blocks and one flush instead of a
//! thousand writes.
//!
//! - [`AppendRegion::combining`] claims the region: the claim lives in the
//!   frontier's tail word ([`crate::frontier::AppendFrontier::claim`]), taken
//!   under a gate pass with nothing in flight, so an ordinary append, batch
//!   or submitter append already past its own checks fails at its
//!   reservation (`NotWritten(InvalidOptions)`) instead of moving the tail
//!   under the combining tail's announced positions. Recycle, release and
//!   `resume_at` are refused while claimed.
//! - The tail is one [`TailState`] per region generation (kept in
//!   `LiveRegion::ext`), shared by every handle: its buffer, where it starts, its sequence and the handle count,
//!   all under one lock. The handle count, the claim and its release change
//!   only under that lock; the last handle's drop writes the tail and gives
//!   the claim back.
//! - A tail is written as one ordinary append of whole blocks (reserved by
//!   [`crate::frontier::AppendFrontier::reserve_claimed`] under the lock,
//!   its start checked against the position the tail announced: a mismatch
//!   poisons), when the next record does not fit, at `flush_through`,
//!   `sync_through`, or the last drop. A written block is never rewritten:
//!   the next tail starts at the next block boundary, the last block padded
//!   with zeros.
//! - No `WriteTicket` stands for bytes not yet written (D-080): an append
//!   returns a [`Packed`], and `flush_through` mints the ticket only once
//!   the frontier's completed prefix covers the record.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use store_io_core::error::{Error, FirstCause, NotWrittenCause, Op};
use store_io_core::id::{Generation, RegionId};
use store_io_platform::{IoBuf, Platform};

use crate::exec::{Next, Source};
use crate::frontier::AppendFrontier;
use crate::gate::Pass;
use crate::io::{ctx, not_written, zero_tail};
use crate::lifecycle::retired_error;
use crate::mapped::Mapped;
use crate::receipt::{DurableReceipt, WriteTicket};
use crate::region::AppendRegion;
use crate::settle::{Wrote, settle_pumped};
use crate::store::LiveRegion;

/// One region generation's combining tail.
#[derive(Debug, Default)]
pub(crate) struct TailState {
    tail: Mutex<Tail>,
}

#[derive(Debug, Default)]
struct Tail {
    /// The staged bytes (the buffer's length), kept across tail writes; `None`
    /// until the first record, or after a write that did not give it back.
    buf: Option<IoBuf>,
    /// The region offset the tail starts at: the frontier's tail, which only
    /// this tail's writes move while claimed.
    start: u64,
    /// The tail's sequence: one more at each tail write, never reset, so a
    /// [`Packed`] names its tail unambiguously across claims.
    seq: u64,
    /// Live [`CombiningRegion`] handles.
    handles: usize,
}

impl Tail {
    fn staged(&self) -> usize {
        self.buf.as_ref().map_or(0, IoBuf::len)
    }
}

impl TailState {
    fn lock(&self) -> MutexGuard<'_, Tail> {
        self.tail.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A record appended to a [`CombiningRegion`]: where it lies in the region,
/// and the tail holding it. Checked like a ticket (the store, region and
/// generation that made it). Its bytes may not be written yet: pass it to
/// [`CombiningRegion::flush_through`] for a [`WriteTicket`], or to
/// [`CombiningRegion::sync_through`] to make it durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packed {
    region: RegionId,
    generation: Generation,
    epoch: u64,
    offset: u64,
    end: u64,
    seq: u64,
}

impl Packed {
    /// The record's first byte, as a region offset (not block aligned).
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// One past the record's last byte.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.end
    }

    /// The region generation it was appended to.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.generation
    }
}

/// An append region claimed for write combining (R5.8), from
/// [`AppendRegion::combining`].
///
/// Records are copied back to back into one block-aligned tail in memory
/// (one pooled buffer of the store's largest ordinary write) and written
/// together: when the next record does not fit, at
/// [`Self::flush_through`] or [`Self::sync_through`], and when the last
/// handle drops. After each tail write the next record starts at the next
/// block boundary, the last block padded with zeros, so a record format
/// read back with [`AppendRegion::scan`] must tolerate zeros at the end of
/// a group (a zero length or marker that skips to the next block).
///
/// While any handle lives the region refuses every other append
/// (`AppendRegion::append` and `append_after`, batches, submitter appends:
/// `NotWritten(InvalidOptions)`), `resume_at`, recycle and release. A
/// handle holds no gate pass between calls. Handles are cheap to clone and
/// share one tail.
///
/// A record not yet written is lost on a process crash as well as a power
/// loss (a completed ordinary append survives a process crash).
///
/// The last handle's drop writes the tail and may block on that write. If
/// it fails, nothing can report it: the store is poisoned (the records
/// announced must not be overwritten) and the claim kept. Call
/// [`Self::flush_through`] or [`Self::sync_through`] on the last record
/// before dropping the last handle to see the error instead.
pub struct CombiningRegion<P: Platform>
where
    P::Queue: Send,
{
    region: AppendRegion<P>,
    tail: Arc<TailState>,
}

impl<P: Platform> AppendRegion<P>
where
    P::Queue: Send,
{
    /// Claims the region for write combining and returns a handle to its
    /// tail; on a region already claimed, another handle to the same tail.
    ///
    /// # Errors
    ///
    /// `NotWritten(TooManyInFlight)` while appends are in flight, or a
    /// recycle or release this call raced is under way (retry once they
    /// drain or it ends); `NotWritten(NotPositioned)` on a reopened region
    /// before `resume_at`; as [`Self::append`] for a read-only or poisoned
    /// store, or a recycled or released region.
    pub fn combining(&self) -> Result<CombiningRegion<P>, Error> {
        let (f, _pass) = self.writable()?;
        let state = self.state();
        let ext = Arc::clone(state.ext.get_or_init(|| Arc::new(TailState::default())));
        // Only this module fills `ext`.
        let tail = ext
            .downcast::<TailState>()
            .map_err(|_| not_written(NotWrittenCause::InvalidOptions, ctx(state)))?;
        let mut t = tail.lock();
        if t.handles == 0 {
            crate::test_hook::step(crate::test_hook::Step::BeforeClaim);
            f.claim().map_err(|cause| not_written(cause, ctx(state)))?;
            // A recycle or release may have closed the gate since this pass
            // was had: checked after the claim, as `Store::retire` checks
            // the claim after closing, so at least one of the two backs off
            // and no handle ever lives behind a gate that waits for a pass.
            if state.gate.live().is_err() {
                f.release_claim();
                return Err(not_written(NotWrittenCause::TooManyInFlight, ctx(state)));
            }
            t.start = f.tail();
        }
        t.handles += 1;
        drop(t);
        Ok(CombiningRegion {
            region: self.clone(),
            tail,
        })
    }
}

impl<P: Platform> Clone for CombiningRegion<P>
where
    P::Queue: Send,
{
    fn clone(&self) -> Self {
        self.tail().lock().handles += 1;
        Self {
            region: self.region.clone(),
            tail: Arc::clone(&self.tail),
        }
    }
}

impl<P: Platform> CombiningRegion<P>
where
    P::Queue: Send,
{
    fn state(&self) -> &LiveRegion {
        self.region.state()
    }

    fn tail(&self) -> &TailState {
        &self.tail
    }

    fn frontier(&self) -> Result<&AppendFrontier, Error> {
        // A claimed region is an append region: it always has one.
        self.state()
            .frontier
            .as_ref()
            .ok_or_else(|| not_written(NotWrittenCause::NotReady, ctx(self.state())))
    }

    /// The error of a call that found the store poisoned.
    fn poisoned(&self) -> Error {
        Error::Poisoned {
            first: self
                .region
                .store()
                .inner
                .domain
                .poisoned()
                .unwrap_or(FirstCause {
                    op: Some(Op::Write),
                    raw: None,
                }),
        }
    }

    /// A gate pass. While the region is claimed a closed gate is one a
    /// recycle or release is about to open again (`Store::retire` checks
    /// the claim after closing and reopens at once, waiting for nothing), so
    /// it is waited out: the last handle's tail write must not fail for it.
    fn enter(&self) -> Result<Pass<'_>, Error> {
        let state = self.state();
        loop {
            match state.gate.enter() {
                Ok(p) => return Ok(p),
                Err(_) if self.frontier().is_ok_and(AppendFrontier::claimed) => {
                    std::thread::yield_now();
                }
                Err(why) => return Err(retired_error(why, state)),
            }
        }
    }

    /// A gate pass and the store's write checks. Taken before the tail's
    /// lock, never under it.
    fn pass(&self) -> Result<Pass<'_>, Error> {
        let pass = self.enter()?;
        self.region.store().ready_for(self.state())?;
        Ok(pass)
    }

    /// The largest record [`Self::append`] accepts: one tail.
    #[must_use]
    pub fn max_record(&self) -> usize {
        self.region.store().chunk()
    }

    /// Copies `data` (1 to [`Self::max_record`] bytes) into the tail and
    /// returns where it lies. Nothing is written unless the record does not
    /// fit in the tail, which is written first.
    ///
    /// # Errors
    ///
    /// Before anything changes: `NotWritten(Empty | TooLarge)`,
    /// `NotWritten(RegionFull)` if the record would end past the region's
    /// data size, `NotWritten(ReadOnly)`, `Poisoned`; as
    /// [`AppendRegion::append`] for the tail written to make room
    /// (`DurabilityUnknown` once its write was submitted);
    /// `NotWritten(PoolExhausted)` if the tail has no buffer and none is
    /// free (the tail written to make room, if any, stays written).
    pub fn append(&self, data: &[u8]) -> Result<Packed, Error> {
        let s = self.region.store();
        let state = self.state();
        let c = ctx(state);
        if data.is_empty() {
            return Err(not_written(NotWrittenCause::Empty, c));
        }
        let chunk = s.chunk();
        if data.len() > chunk {
            return Err(not_written(NotWrittenCause::TooLarge, c));
        }
        let pass = self.pass()?;
        let block = s.block();
        let mut t = self.tail().lock();
        let staged = t.staged();
        let fits = staged + data.len() <= chunk;
        // Where the record lands: after the staged bytes, or at the start of
        // the next tail (the next block boundary).
        let at = if fits {
            t.start + staged as u64
        } else {
            t.start + (staged as u64).div_ceil(block) * block
        };
        let end = at + data.len() as u64;
        // The limit is block aligned: a record ending within it is padded
        // within it too.
        if end > self.frontier()?.limit() {
            return Err(not_written(NotWrittenCause::RegionFull, c));
        }
        if !fits {
            self.write_tail(&mut t, &pass)?;
        }
        if t.buf.is_none() {
            let mut buf = s.take(chunk, c)?;
            // Length 0 always fits.
            let _empty = buf.set_len(0);
            t.buf = Some(buf);
        }
        if let Some(buf) = t.buf.as_mut() {
            let l = buf.len();
            buf.as_mut_capacity()[l..l + data.len()].copy_from_slice(data);
            // `l + len ≤ chunk ≤ capacity`.
            let _fits = buf.set_len(l + data.len());
        }
        debug_assert_eq!(at, t.start + (t.staged() - data.len()) as u64);
        Ok(Packed {
            region: state.id,
            generation: state.generation,
            epoch: s.inner.epoch,
            offset: at,
            end,
            seq: t.seq,
        })
    }

    /// Writes the tail (held under its lock, the caller's pass held) as one
    /// append of whole blocks at the position it announced, and starts the
    /// next tail at the next block boundary.
    fn write_tail(&self, t: &mut Tail, _pass: &Pass<'_>) -> Result<(), Error> {
        let staged = t.staged();
        if staged == 0 {
            return Ok(());
        }
        let s = self.region.store();
        let state = self.state();
        let c = ctx(state);
        let f = self.frontier()?;
        let (mut lane, reserved) = s.lane_and_claimed_reservation(state, f, staged as u64, c)?;
        let r = reserved.range();
        if r.start != t.start {
            // The tail moved under the claim: the bytes would land where no
            // record says they are. The armed reservation poisons as it drops.
            drop(reserved);
            return Err(self.poisoned());
        }
        let Some(mut buf) = t.buf.take() else {
            // A staged tail has its buffer; were it gone, the armed
            // reservation poisons as it drops.
            drop(reserved);
            return Err(self.poisoned());
        };
        let padded = (r.end - r.start) as usize;
        zero_tail(&mut buf.as_mut_capacity()[staged..padded]);
        // A pooled buffer's capacity is whole blocks, at least a chunk.
        let _fits = buf.set_len(padded);
        let mut src = TailSource {
            buf: Some(buf),
            at: r.start,
            back: None,
        };
        let outcome = s.pump(state, &mut lane, &mut Mapped::new(&state.map, &mut src));
        t.buf = src.back.take().map(|mut b| {
            let _empty = b.set_len(0);
            b
        });
        t.start = r.end;
        t.seq += 1;
        // As `AppendRegion::append`: the settle step completes the
        // reservation or poisons.
        let r = reserved.disarm();
        settle_pumped(s, state, Wrote::Append(r), outcome).map(|_ticket| ())
    }

    /// Checks that `p` was appended to this region's generation in this
    /// open store.
    fn check(&self, p: &Packed) -> Result<(), Error> {
        let s = self.region.store();
        let state = self.state();
        let c = ctx(state);
        // An epoch names one open of one store in this process.
        if p.epoch != s.inner.epoch || p.region != state.id {
            return Err(not_written(NotWrittenCause::ForeignPosition, c));
        }
        if p.generation != state.generation {
            return Err(not_written(NotWrittenCause::StaleGeneration, c));
        }
        Ok(())
    }

    /// Writes the tail holding `p` if it is not written yet, checks that
    /// every append up to `p` has completed, and returns a ticket from the
    /// start of `p`'s first block to its end (its own, whoever wrote the
    /// tail), usable with
    /// [`AppendRegion::sync_through`] or any barrier that takes tickets.
    ///
    /// # Errors
    ///
    /// `NotWritten(ForeignPosition | StaleGeneration)` for a record of
    /// another store, region or generation; as [`Self::append`] for the
    /// tail write; `Poisoned` (also when the record's tail failed to write
    /// on another call).
    pub fn flush_through(&self, p: &Packed) -> Result<WriteTicket, Error> {
        self.check(p)?;
        let s = self.region.store();
        let state = self.state();
        let block = s.block();
        let pass = self.pass()?;
        {
            // A record of this generation in this open names this tail or
            // an earlier one: sequences only grow.
            let mut t = self.tail().lock();
            if p.seq == t.seq {
                self.write_tail(&mut t, &pass)?;
            }
        }
        drop(pass);
        // Tails are written whole under the lock, so this never waits; it
        // is the proof of completion, not just of a write by someone (a
        // tail whose write failed on another call is a hole the prefix
        // never passes): the proof
        // `sync_through` uses, and only then the ticket (its flush is one
        // issued after).
        let domain = &s.inner.domain;
        if !self
            .frontier()?
            .wait_completed(p.end, || domain.poisoned().is_some())
        {
            return Err(self.poisoned());
        }
        Ok(s.ticket(state, p.offset / block * block, p.end))
    }

    /// [`Self::flush_through`], then the region's barrier: everything
    /// appended up to and including `p` is durable on return.
    ///
    /// # Errors
    ///
    /// As [`Self::flush_through`] and [`AppendRegion::sync_through`].
    pub fn sync_through(&self, p: &Packed) -> Result<DurableReceipt, Error> {
        let ticket = self.flush_through(p)?;
        // The claim, not the gate, keeps the generation: a recycle racing
        // the first claim may close the gate for a moment.
        self.region.barrier(&ticket, None)
    }

    /// Reads raw bytes at a block-aligned offset into `out`, as
    /// [`AppendRegion::read`]; bytes still in the tail are served from it
    /// (and its padding as zeros).
    ///
    /// # Errors
    ///
    /// As [`AppendRegion::read`].
    pub fn read(&self, offset: u64, out: &mut [u8]) -> Result<usize, Error> {
        let s = self.region.store();
        let state = self.state();
        let _pass = self.enter()?;
        // The tail's part of the range, copied under its lock, which is not
        // held across the device read: bytes of this tail written meanwhile
        // are the same on the device. A record appended after the copy may
        // be shown or hidden (as zeros), as for any read racing an append.
        let part = {
            let t = self.tail().lock();
            t.buf.as_ref().filter(|b| !b.is_empty()).and_then(|buf| {
                let staged = buf.as_slice();
                let tail_end = t.start + (staged.len() as u64).div_ceil(s.block()) * s.block();
                let from = offset.max(t.start);
                let to = offset.saturating_add(out.len() as u64).min(tail_end);
                (from < to).then(|| {
                    // Past the staged bytes, nothing (the read then refuses
                    // an unaligned offset).
                    let (a, b) = ((from - t.start) as usize, (to - t.start) as usize);
                    let (a, b) = (a.min(staged.len()), b.min(staged.len()));
                    (from, to, staged[a..b].to_vec())
                })
            })
        };
        let n = s.read_at(state, offset, out)?;
        // A read fills `out` or fails.
        if let Some((from, to, bytes)) = part {
            let dst = &mut out[(from - offset) as usize..(to - offset) as usize];
            dst[..bytes.len()].copy_from_slice(&bytes);
            zero_tail(&mut dst[bytes.len()..]);
        }
        Ok(n)
    }

    /// The region handle this tail combines for.
    #[must_use]
    pub fn region(&self) -> &AppendRegion<P> {
        &self.region
    }
}

impl<P: Platform> Drop for CombiningRegion<P>
where
    P::Queue: Send,
{
    fn drop(&mut self) {
        // The pass before the lock, as every call takes them.
        let pass = self.pass();
        let mut t = self.tail().lock();
        t.handles -= 1;
        if t.handles > 0 {
            return;
        }
        let written = match &pass {
            Ok(pass) => self.write_tail(&mut t, pass),
            Err(_) if t.staged() == 0 => Ok(()),
            Err(e) => Err(e.clone()),
        };
        if let Err(_e) = written {
            // A claim given back over an unwritten tail would let ordinary
            // appends overwrite the span its records announced: the store is
            // poisoned instead and the claim kept.
            let s = self.region.store();
            s.inner.domain.poison(FirstCause {
                op: Some(Op::Write),
                raw: None,
            });
            s.wake_frontiers();
            return;
        }
        // The buffer goes back to the pool; a later claim takes one again.
        t.buf = None;
        if let Ok(f) = self.frontier() {
            f.release_claim();
        }
    }
}

impl<P: Platform> core::fmt::Debug for CombiningRegion<P>
where
    P::Queue: Send,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("CombiningRegion")
            .field(self.region.state())
            .finish()
    }
}

/// The tail's one buffer, written at a region offset and given back when
/// its write completes in full, for the next tail.
struct TailSource {
    buf: Option<IoBuf>,
    at: u64,
    back: Option<IoBuf>,
}

impl Source for TailSource {
    fn next(&mut self) -> Next {
        match self.buf.take() {
            Some(buf) => Next::Write(self.at, buf),
            None => Next::Done,
        }
    }

    fn recycle(&mut self, buf: IoBuf) {
        self.back = Some(buf);
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::Path;

    use store_io_sim::{SimConfig, SimPlatform};

    use super::*;
    use crate::store::{Store, StoreOptions};

    fn region() -> (Store<SimPlatform>, AppendRegion<SimPlatform>) {
        let p = SimPlatform::new(SimConfig::volatile(41));
        let s = Store::create(p, Path::new("/db"), StoreOptions::default()).unwrap();
        let wal = s.provision_append_region("wal", 1 << 20).unwrap();
        (s, wal)
    }

    fn frontier(wal: &AppendRegion<SimPlatform>) -> &AppendFrontier {
        wal.state().frontier.as_ref().unwrap()
    }

    /// A plain append racing the claim (row 19): parked holding its lane,
    /// before its reservation, while another thread claims the region, it
    /// is refused `InvalidOptions` with nothing reserved or poisoned; the
    /// combining tail starts where the frontier was. A batch's write the
    /// same.
    #[test]
    fn test_an_append_parked_before_its_reservation_yields_to_a_claim() {
        use crate::test_hook::{Step, lib_tests};
        use std::sync::atomic::{AtomicBool, Ordering as O};
        let (s, wal) = region();
        let t = wal.append(b"before the race").unwrap();
        let _receipt = wal.sync_through(&t).unwrap();
        for batch in [false, true] {
            let tail = wal.tail();
            let (ready, go) = (
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            );
            let got = std::thread::scope(|scope| {
                let appender = {
                    let (ready, go) = (ready.clone(), go.clone());
                    let wal = &wal;
                    scope.spawn(move || {
                        lib_tests::at(
                            Step::AppendReserve,
                            Box::new(move || {
                                ready.store(true, O::SeqCst);
                                // A test that never releases it fails here
                                // rather than hanging its scope.
                                let deadline =
                                    std::time::Instant::now() + std::time::Duration::from_secs(30);
                                while !go.load(O::SeqCst) {
                                    assert!(
                                        std::time::Instant::now() < deadline,
                                        "never released from the reservation"
                                    );
                                    std::thread::yield_now();
                                }
                            }),
                        );
                        let got = if batch {
                            let mut b = wal.batch();
                            let _len = b.append(b"raced").unwrap();
                            b.write().map(drop)
                        } else {
                            wal.append(b"raced").map(drop)
                        };
                        lib_tests::clear();
                        got
                    })
                };
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                while !ready.load(O::SeqCst) && std::time::Instant::now() < deadline {
                    std::thread::yield_now();
                }
                let parked = ready.load(O::SeqCst);
                let c = parked.then(|| wal.combining());
                go.store(true, O::SeqCst);
                let got = appender.join().unwrap();
                assert!(parked, "the append never reached its reservation");
                (got, c)
            });
            let (got, c) = got;
            assert!(
                matches!(
                    got,
                    Err(Error::NotWritten {
                        cause: NotWrittenCause::InvalidOptions,
                        ..
                    })
                ),
                "batch {batch}: {got:?}"
            );
            assert!(s.poisoned().is_none());
            assert_eq!(wal.tail(), tail, "batch {batch}: nothing reserved");
            let c = c.unwrap().unwrap();
            let pk = c.append(b"combined").unwrap();
            assert_eq!(pk.offset(), tail, "batch {batch}");
            let _receipt = c.sync_through(&pk).unwrap();
            drop(c);
            let mut block = vec![0u8; 4096];
            assert_eq!(wal.read(pk.offset(), &mut block).unwrap(), 4096);
            assert_eq!(&block[..8], b"combined");
        }
    }

    /// The tail written where it announced, or nowhere: a frontier moved
    /// under the claim poisons the store at the tail's reservation, and
    /// nothing is written there.
    #[test]
    fn test_a_tail_moved_under_the_claim_poisons() {
        let (s, wal) = region();
        let c = wal.combining().unwrap();
        let a = c.append(b"announced at 0").unwrap();
        let f = frontier(&wal);
        let moved = f.reserve_claimed(4096).unwrap();
        f.complete(moved);
        let e = c.flush_through(&a).unwrap_err();
        assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
        assert!(s.poisoned().is_some());
        let e = c.append(b"x").unwrap_err();
        assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
        drop(c);
        assert!(f.claimed(), "no claim given back over an unwritten tail");
    }

    /// The last drop's tail write refused before any reservation (here the
    /// claim gone from under it, so nothing poisoned the store on the way):
    /// the drop poisons the store itself and keeps the claim.
    #[test]
    fn test_a_drop_whose_tail_write_fails_poisons_and_keeps_the_claim() {
        let (s, wal) = region();
        let c = wal.combining().unwrap();
        let _packed = c.append(b"never written").unwrap();
        let f = frontier(&wal);
        f.release_claim();
        assert!(s.poisoned().is_none());
        drop(c);
        assert!(s.poisoned().is_some(), "the drop poisoned");
        assert_eq!(f.tail(), 0, "nothing reserved");
    }

    /// A claim racing a recycle that closed the gate after the claim's
    /// pass was had and found no claim: the claim, checking the gate after
    /// taking itself, gives itself back (a cause to retry on), and the
    /// recycle goes on.
    #[test]
    fn test_a_claim_behind_a_closing_gate_gives_itself_back() {
        use crate::test_hook::{Step, lib_tests};
        use std::sync::atomic::{AtomicBool, Ordering as O};
        let (_s, wal) = region();
        let state = std::sync::Arc::clone(wal.state());
        let (ready, closed) = (
            std::sync::Arc::new(AtomicBool::new(false)),
            std::sync::Arc::new(AtomicBool::new(false)),
        );
        std::thread::scope(|scope| {
            let claimer = {
                let (ready, closed, wal) = (ready.clone(), closed.clone(), wal.clone());
                scope.spawn(move || {
                    lib_tests::at(
                        Step::BeforeClaim,
                        Box::new(move || {
                            ready.store(true, O::SeqCst);
                            while !closed.load(O::SeqCst) {
                                std::thread::yield_now();
                            }
                        }),
                    );
                    let got = wal.combining().map(drop);
                    lib_tests::clear();
                    got
                })
            };
            while !ready.load(O::SeqCst) {
                std::thread::yield_now();
            }
            let set = closed.clone();
            lib_tests::at(
                Step::RecycleDraining,
                Box::new(move || set.store(true, O::SeqCst)),
            );
            let next = wal.recycle();
            lib_tests::clear();
            let got = claimer.join().unwrap();
            assert!(
                matches!(
                    got,
                    Err(Error::NotWritten {
                        cause: NotWrittenCause::TooManyInFlight,
                        ..
                    })
                ),
                "{got:?}"
            );
            assert!(next.is_ok(), "{next:?}");
        });
        assert!(
            !state.frontier.as_ref().unwrap().claimed(),
            "the claim given back"
        );
    }

    /// A record whose tail write fails on another call while this call
    /// waits for the tail's lock (its pass had before the poison): the
    /// tail is written, as far as sequences go, but its bytes are a hole,
    /// so the frontier's completed prefix refuses the record a ticket.
    #[test]
    fn test_a_record_whose_tail_failed_on_another_call_gets_no_ticket() {
        use crate::test_hook::{Step, lib_tests};
        use std::sync::atomic::{AtomicBool, Ordering as O};
        let p = SimPlatform::new(SimConfig::volatile(43));
        let s = Store::create(p.clone(), Path::new("/db"), StoreOptions::default()).unwrap();
        let wal = s.provision_append_region("wal", 1 << 20).unwrap();
        let one = wal.combining().unwrap();
        let two = one.clone();
        let a = one.append(b"first").unwrap();
        let b = two.append(b"second").unwrap();
        p.with_world(|w| w.faults_mut().fail_write = Some(w.writes() + 1));
        let writing = std::sync::Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let writer = {
                let writing = writing.clone();
                scope.spawn(move || {
                    lib_tests::at(
                        Step::PumpPiece,
                        Box::new(move || {
                            writing.store(true, O::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(200));
                        }),
                    );
                    let got = two.flush_through(&b);
                    lib_tests::clear();
                    got
                })
            };
            while !writing.load(O::SeqCst) {
                std::thread::yield_now();
            }
            let got = one.flush_through(&a);
            assert!(matches!(got, Err(Error::Poisoned { .. })), "{got:?}");
            let wrote = writer.join().unwrap();
            assert!(
                matches!(wrote, Err(Error::DurabilityUnknown { .. })),
                "{wrote:?}"
            );
        });
    }

    /// A recycle that found the region unclaimed, then closed its gate
    /// over a claim taken meanwhile: a combining call meeting the closed
    /// gate waits until the recycle reopens it, and succeeds.
    #[test]
    fn test_a_combining_call_waits_out_a_closing_it_won() {
        use crate::test_hook::{Step, lib_tests};
        use std::sync::atomic::{AtomicU8, Ordering as O};
        let (_s, wal) = region();
        // 1: the recycle is about to close; 2: claimed; 3: closed;
        // 4: appending.
        let stage = std::sync::Arc::new(AtomicU8::new(0));
        let wait = |stage: &AtomicU8, at: u8| {
            while stage.load(O::SeqCst) < at {
                std::thread::yield_now();
            }
        };
        std::thread::scope(|scope| {
            let recycler = {
                let (stage, wal) = (stage.clone(), wal.clone());
                scope.spawn(move || {
                    let s1 = stage.clone();
                    lib_tests::at(
                        Step::RetireClosing,
                        Box::new(move || {
                            s1.store(1, O::SeqCst);
                            wait(&s1, 2);
                        }),
                    );
                    let s3 = stage.clone();
                    lib_tests::at(
                        Step::RetireClosed,
                        Box::new(move || {
                            s3.store(3, O::SeqCst);
                            wait(&s3, 4);
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }),
                    );
                    let got = wal.recycle().map(drop);
                    lib_tests::clear();
                    got
                })
            };
            wait(&stage, 1);
            let c = wal.combining().unwrap();
            stage.store(2, O::SeqCst);
            wait(&stage, 3);
            stage.store(4, O::SeqCst);
            let p = c.append(b"through the closing").unwrap();
            let e = recycler.join().unwrap().unwrap_err();
            assert!(
                matches!(
                    e,
                    Error::NotWritten {
                        cause: NotWrittenCause::InvalidOptions,
                        ..
                    }
                ),
                "{e:?}"
            );
            let _durable = c.sync_through(&p).unwrap();
        });
    }

    /// The last drop on a poisoned store, its tail empty: nothing to write,
    /// so the claim is given back.
    #[test]
    fn test_an_empty_tails_last_drop_on_a_poisoned_store_gives_the_claim_back() {
        let (s, wal) = region();
        let c = wal.combining().unwrap();
        s.inner.domain.poison(FirstCause {
            op: Some(Op::Write),
            raw: None,
        });
        drop(c);
        assert!(!frontier(&wal).claimed());
    }

    /// The last drop gives the tail's buffer back to the pool.
    #[test]
    fn test_the_last_drop_gives_the_buffer_back() {
        let (s, wal) = region();
        let free = || -> usize { s.inner.pool.occupancy().iter().map(|c| c.1).sum() };
        let before = free();
        let c = wal.combining().unwrap();
        let _p = c.append(b"one record").unwrap();
        assert_eq!(free(), before - 1, "the tail holds one buffer");
        drop(c);
        assert_eq!(free(), before);
    }

    /// A store poisoned after the tail writer's pass was had: nothing is
    /// reserved.
    #[test]
    fn test_a_tail_write_never_reserves_on_a_poisoned_store() {
        let (s, wal) = region();
        let c = wal.combining().unwrap();
        let _p = c.append(b"staged").unwrap();
        let pass = c.pass().unwrap();
        s.inner.domain.poison(FirstCause {
            op: Some(Op::Write),
            raw: None,
        });
        let mut t = c.tail().lock();
        let e = c.write_tail(&mut t, &pass).unwrap_err();
        assert!(matches!(e, Error::Poisoned { .. }), "{e:?}");
        assert_eq!(frontier(&wal).tail(), 0, "nothing reserved");
    }

    /// An empty tail's last drop gives the claim back with no write.
    #[test]
    fn test_an_empty_tail_gives_the_claim_back() {
        let (s, wal) = region();
        let c = wal.combining().unwrap();
        assert!(frontier(&wal).claimed());
        drop(c);
        assert!(!frontier(&wal).claimed());
        assert!(s.poisoned().is_none());
    }
}
