//! Parallel queues (`QueueConfig::parallel`, D-096): the platform contract
//! holds whether a backend runs the operations on worker threads (the Linux
//! synchronous tier) or ignores the hint (IOCP, io_uring, the simulator).

use store_io_platform::{CompletionBuf, Digest, Digested, IoOp, Platform, Queue, QueueConfig};

use super::{BLOCK, Check, Ctx, durable_and_flushes_on, many_in_flight_on, pattern, queue_full_on};

impl<P: Platform> Ctx<'_, P> {
    /// A queue asked to run its operations concurrently
    /// ([`QueueConfig::parallel`]); backends that are already asynchronous
    /// ignore the hint.
    pub(super) fn parallel_queue(&self, depth: u32) -> Result<P::Queue, String> {
        let cfg = QueueConfig::default()
            .with_depth(depth)
            .with_parallel(true)
            .with_pool_threads(4)
            .with_owner(self.owner);
        super::ok(self.p.queue(cfg), "parallel queue")
    }
}

pub(super) fn many_in_flight<P: Platform>(c: &Ctx<'_, P>) -> Check {
    many_in_flight_on(c, c.parallel_queue(16)?)
}

pub(super) fn durable_and_flushes<P: Platform>(c: &Ctx<'_, P>) -> Check {
    durable_and_flushes_on(c, c.parallel_queue(4)?)
}

pub(super) fn digests<P: Platform>(c: &Ctx<'_, P>) -> Check {
    digests_on(c, c.queue(16)?)
}

pub(super) fn parallel_digests<P: Platform>(c: &Ctx<'_, P>) -> Check {
    digests_on(c, c.parallel_queue(16)?)
}

/// FNV-1a, 64-bit: the digest the scenarios ask for (any function will
/// do; the queue never looks at its value).
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Every completion `q` has for `n` operations, with its digest.
fn drain_digested<Q: Queue>(
    q: &mut Q,
    n: usize,
) -> Result<Vec<(u64, store_io_platform::Completion, Option<Digested>)>, String> {
    let mut out = CompletionBuf::with_capacity(n.max(1));
    let mut got = Vec::new();
    while got.len() < n {
        let _added = super::ok(q.wait(1, &mut out), "wait")?;
        got.extend(out.drain_digested().map(|(c, d)| (c.tag, c, d)));
    }
    Ok(got)
}

/// Writes and reads asked for a digest (contract 6): a queue may report
/// none, but one it reports is the digest of exactly the bytes its
/// completion says were transferred, cut where asked (at the start, mid
/// block, at a block, at the end, past it); a short read's is of the
/// bytes read; a flush has none.
fn digests_on<P: Platform>(c: &Ctx<'_, P>, mut q: P::Queue) -> Check {
    let dir = c.dir()?;
    let len = 2 * BLOCK;
    let f = c.file(&dir, "g", 8 * len as u64)?;
    let cuts = [0, 1, BLOCK, len, len + 9, 77, BLOCK + 1, len - 1];
    let bytes: Vec<Vec<u8>> = (0..8u8).map(|i| pattern(i + 40, len)).collect();
    for (i, cut) in cuts.iter().enumerate() {
        let buf = c.buf(&bytes[i])?;
        let op = IoOp::Write {
            file: &f,
            offset: (i * len) as u64,
            buf,
            dsync: false,
        };
        q.submit_digested(op, i as u64, Digest::new(fnv, *cut))
            .map_err(|r| format!("write {i} refused: {:?}", r.raw))?;
    }
    for (tag, comp, d) in drain_digested(&mut q, 8)? {
        let i = usize::try_from(tag).unwrap_or(usize::MAX);
        check!(i < 8, "completion tag {tag} unknown");
        check!(comp.result == Ok(len), "write {i}: {:?}", comp.result);
        let want = Digest::new(fnv, cuts[i]).apply(&bytes[i]);
        check!(
            d.is_none_or(|d| d == want),
            "write {i}'s digest {d:?}, want {want:?}"
        );
    }
    // Each run read back, the last one past the file's end (short).
    for (i, cut) in cuts.iter().enumerate() {
        let tail = i == 7;
        let buf = c.buf(&vec![0; if tail { 2 * len } else { len }])?;
        let op = IoOp::Read {
            file: &f,
            offset: (i * len) as u64,
            buf,
        };
        q.submit_digested(op, i as u64, Digest::new(fnv, *cut))
            .map_err(|r| format!("read {i} refused: {:?}", r.raw))?;
        let (_, comp, d) = drain_digested(&mut q, 1)?
            .pop()
            .ok_or("no read completion")?;
        match comp.result {
            Ok(n) => {
                let back = comp.buf.as_ref().ok_or("a read returned no buffer")?;
                let got = back.as_slice().get(..n).ok_or("a read past its buffer")?;
                check!(
                    n <= len && got == &bytes[i][..n],
                    "read {i} returned other bytes"
                );
                check!(tail || n == len, "read {i}: {n} of {len}");
                let want = Digest::new(fnv, *cut).apply(got);
                check!(
                    d.is_none_or(|d| d == want),
                    "read {i}'s digest {d:?}, want {want:?}"
                );
            }
            Err(e) => {
                check!(tail, "read {i}: {e}");
                check!(d.is_none(), "a failed read reported a digest");
            }
        }
    }
    q.submit_digested(IoOp::FlushData { file: &f }, 9, Digest::new(fnv, 0))
        .map_err(|r| format!("flush refused: {:?}", r.raw))?;
    let (_, comp, d) = drain_digested(&mut q, 1)?
        .pop()
        .ok_or("no flush completion")?;
    check!(comp.result.is_ok(), "flush: {:?}", comp.result);
    check!(d.is_none(), "a flush reported a digest");
    Ok(())
}

pub(super) fn queue_full<P: Platform>(c: &Ctx<'_, P>) -> Check {
    queue_full_on(c, c.parallel_queue(2)?)
}

/// Buffers free in the scenario's pool, over every class.
fn free<P>(c: &Ctx<'_, P>) -> usize {
    c.pool.occupancy().iter().map(|&(_, free, _)| free).sum()
}

/// Sixteen writes submitted and the queue dropped at once: the drop waits
/// for what is in flight (or cancels it) and every buffer comes back.
pub(super) fn drop_in_flight<P: Platform>(c: &Ctx<'_, P>) -> Check {
    let dir = c.dir()?;
    let f = c.file(&dir, "x", 1 << 20)?;
    let before = free(c);
    let mut q = c.parallel_queue(16)?;
    for i in 0..16u8 {
        let buf = c.buf(&pattern(i, 4 * BLOCK))?;
        q.submit(
            IoOp::Write {
                file: &f,
                offset: u64::from(i) * 4 * BLOCK as u64,
                buf,
                dsync: false,
            },
            u64::from(i),
        )
        .map_err(|r| format!("write {i} refused: {:?}", r.raw))?;
    }
    check!(
        free(c) + 16 == before,
        "16 buffers should be in flight, {} are",
        before.abs_diff(free(c))
    );
    drop(q);
    let after = free(c);
    check!(
        after == before,
        "{} buffers were not returned after the drop",
        before.abs_diff(after)
    );
    Ok(())
}
