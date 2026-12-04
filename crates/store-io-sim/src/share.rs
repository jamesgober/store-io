//! Shared blocks (a range clone, PLANNING R5.7): which byte ranges of which
//! files name the same blocks.
//!
//! Every pair of files sharing a range is one [`Share`]: a clone of a range
//! some third file already shares adds a pair with that file too, so the
//! blocks stay counted as shared while any two files still name them (a
//! file system's reference count above one). A file that writes, unshares,
//! punches or truncates a range takes its side out of every pair over it,
//! and the pairs' other sides with it.

use crate::world::FileId;

/// `len` bytes at `a_off` of file `a` and at `b_off` of file `b` name the
/// same blocks. Each side carries the number of the clone that gave its
/// file those blocks (`a_seq`, `b_seq`): a change by that file numbered
/// later cuts the pair, one numbered earlier does not. The two differ
/// for a third file's pair (`third`): the third file has had the
/// blocks since its own clone, the target since this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Share {
    pub(crate) a: FileId,
    pub(crate) a_off: u64,
    pub(crate) b: FileId,
    pub(crate) b_off: u64,
    pub(crate) len: u64,
    pub(crate) a_seq: u64,
    pub(crate) b_seq: u64,
}

impl Share {
    /// `[s, e)` of `file`'s side of the pair, if `file` is one of its two.
    fn side(&self, file: FileId) -> Option<(u64, u64)> {
        if self.a == file {
            Some((self.a_off, self.a_off + self.len))
        } else if self.b == file {
            Some((self.b_off, self.b_off + self.len))
        } else {
            None
        }
    }

    /// The number of `file`'s side (`u64::MAX` if it has none).
    fn seq_of(&self, file: FileId) -> u64 {
        if self.a == file {
            self.a_seq
        } else if self.b == file {
            self.b_seq
        } else {
            u64::MAX
        }
    }

    /// The pair cut to `[s, e)` of `file`'s side (which it must have),
    /// with the other side moved by the same amount.
    fn cut(&self, file: FileId, s: u64, e: u64) -> Self {
        let (from, _) = self.side(file).unwrap_or((s, e));
        let d = s - from;
        Self {
            a_off: self.a_off + d,
            b_off: self.b_off + d,
            len: e - s,
            ..*self
        }
    }
}

/// Takes `[off, end)` of `file` out of every pair whose `file` side is
/// numbered before `before`: the parts outside the range stay, as pairs
/// of their own. Returns the pieces removed.
pub(crate) fn split(
    shares: &mut Vec<Share>,
    file: FileId,
    off: u64,
    end: u64,
    before: u64,
) -> Vec<Share> {
    if off >= end {
        return Vec::new();
    }
    let mut kept = Vec::with_capacity(shares.len());
    let mut removed = Vec::new();
    for sh in shares.drain(..) {
        let Some((s, e)) = sh.side(file) else {
            kept.push(sh);
            continue;
        };
        if e <= off || s >= end || sh.seq_of(file) >= before {
            kept.push(sh);
            continue;
        }
        let (cs, ce) = (s.max(off), e.min(end));
        if s < cs {
            kept.push(sh.cut(file, s, cs));
        }
        if ce < e {
            kept.push(sh.cut(file, ce, e));
        }
        removed.push(sh.cut(file, cs, ce));
    }
    *shares = kept;
    removed
}

/// The pairs that sharing `[from_off, from_off + len)` of `from` into
/// `to` at `to_off` adds: one with `from`, and one with each file already
/// sharing a part of that range, over that part; the new sides numbered
/// `seq`.
pub(crate) fn cloned(
    shares: &[Share],
    from: FileId,
    from_off: u64,
    to: FileId,
    to_off: u64,
    len: u64,
    seq: u64,
) -> Vec<Share> {
    let mut out = vec![Share {
        a: from,
        a_off: from_off,
        b: to,
        b_off: to_off,
        len,
        a_seq: seq,
        b_seq: seq,
    }];
    out.extend(third(shares, from, from_off, to, to_off, len, seq));
    out
}

/// The pairs with `to` that a clone of `[from_off, from_off + len)` of
/// `from` to `to_off` gives each third file sharing a part of that range
/// in `shares`, over that part: the third file's side keeps its number in
/// the source pair (a change of the third file that cut that pair cuts
/// this one too), `to`'s side is numbered `seq`.
pub(crate) fn third(
    shares: &[Share],
    from: FileId,
    from_off: u64,
    to: FileId,
    to_off: u64,
    len: u64,
    seq: u64,
) -> Vec<Share> {
    let end = from_off + len;
    let mut out = Vec::new();
    for sh in shares {
        let Some((s, e)) = sh.side(from) else {
            continue;
        };
        if e <= from_off || s >= end {
            continue;
        }
        let (cs, ce) = (s.max(from_off), e.min(end));
        let part = sh.cut(from, cs, ce);
        // The third file's side of that part, and where it lands in `to`.
        let (other, other_off) = if part.a == from {
            (part.b, part.b_off)
        } else {
            (part.a, part.a_off)
        };
        if other == to {
            continue;
        }
        out.push(Share {
            a: other,
            a_off: other_off,
            b: to,
            b_off: to_off + (cs - from_off),
            len: ce - cs,
            a_seq: part.seq_of(other),
            b_seq: seq,
        });
    }
    out
}

/// Whether any part of `[off, end)` of `file` is shared with `other`.
pub(crate) fn shared_with(
    shares: &[Share],
    file: FileId,
    off: u64,
    end: u64,
    other: FileId,
) -> bool {
    shares.iter().any(|sh| {
        let pair = (sh.a == file && sh.b == other) || (sh.b == file && sh.a == other);
        pair && sh.side(file).is_some_and(|(s, e)| s < end && e > off)
    })
}

/// The bytes of `[off, end)` of `file` that any pair shares.
pub(crate) fn bytes(shares: &[Share], file: FileId, off: u64, end: u64) -> u64 {
    let mut parts: Vec<(u64, u64)> = shares
        .iter()
        .filter_map(|sh| sh.side(file))
        .filter(|&(s, e)| s < end && e > off)
        .map(|(s, e)| (s.max(off), e.min(end)))
        .collect();
    parts.sort_unstable();
    let mut total = 0;
    let mut reach = off;
    for (s, e) in parts {
        let s = s.max(reach);
        if e > s {
            total += e - s;
            reach = e;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(a: FileId, a_off: u64, b: FileId, b_off: u64, len: u64) -> Share {
        Share {
            a,
            a_off,
            b,
            b_off,
            len,
            a_seq: 0,
            b_seq: 0,
        }
    }

    #[test]
    fn test_a_write_inside_a_pair_leaves_both_ends_shared() {
        let mut v = vec![pair(1, 0, 2, 100, 50)];
        let removed = split(&mut v, 2, 110, 120, 1);
        assert_eq!(removed, vec![pair(1, 10, 2, 110, 10)]);
        assert_eq!(v, vec![pair(1, 0, 2, 100, 10), pair(1, 20, 2, 120, 30)]);
        assert_eq!(bytes(&v, 1, 0, 50), 40);
        assert_eq!(bytes(&v, 2, 0, 1000), 40);
        assert_eq!(bytes(&v, 3, 0, 1000), 0);
    }

    #[test]
    fn test_a_clone_of_a_shared_range_shares_it_with_every_holder() {
        let v = vec![pair(1, 0, 2, 0, 100)];
        let add: Vec<Share> = cloned(&v, 2, 40, 3, 1000, 100, 0);
        assert_eq!(
            add,
            vec![pair(2, 40, 3, 1000, 100), pair(1, 40, 3, 1000, 60)]
        );
        let mut all = v;
        all.extend(add);
        // File 2 writes its whole side: 1 and 3 still name 60 bytes.
        let _ = split(&mut all, 2, 0, 1000, 1);
        assert_eq!(bytes(&all, 1, 0, 100), 60);
        assert_eq!(bytes(&all, 3, 1000, 1100), 60);
        assert_eq!(bytes(&all, 2, 0, 1000), 0);
    }

    #[test]
    fn test_a_change_cuts_only_pairs_made_before_it() {
        let mut v = vec![
            pair(1, 0, 2, 0, 100),
            Share {
                a_seq: 5,
                b_seq: 5,
                ..pair(1, 0, 3, 0, 100)
            },
        ];
        let removed = split(&mut v, 1, 0, 100, 5);
        assert_eq!(removed, vec![pair(1, 0, 2, 0, 100)]);
        assert_eq!(bytes(&v, 3, 0, 100), 100);
        assert_eq!(bytes(&v, 2, 0, 100), 0);
    }

    #[test]
    fn test_overlapping_pairs_count_each_byte_once() {
        let v = vec![pair(1, 0, 2, 0, 100), pair(1, 50, 3, 0, 100)];
        assert_eq!(bytes(&v, 1, 0, 1000), 150);
        assert_eq!(bytes(&v, 1, 60, 70), 10);
    }
}
