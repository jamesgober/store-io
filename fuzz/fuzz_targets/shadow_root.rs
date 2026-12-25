//! The shadow root and the shadow judge on hostile bytes
//! (`docs/FORMAT.md` section 22).
//!
//! Input: byte 0 picks the container block (`2^(12 + b % 5)`) and, in bit
//! 7, whether the extent length is the one the root's own geometry fields
//! give (so decoding gets past the extent check) or the next 8 bytes; then
//! the root. Properties, beyond never panicking:
//! - whatever the decoder accepts encodes back to exactly the bytes it read
//!   (no field or reserved byte is accepted and then dropped);
//! - an accepted root fits the slot: its caller bytes are within
//!   `caller_capacity`, and every directory entry names a page inside N at
//!   a version no newer than the root's.
//!
//! With byte 0's bit 6 set, the rest is a kind-4 region header payload
//! instead: whatever `decode_shadow_header` accepts encodes back to the
//! same bytes.
//!
//! The judge, on two slots built from the input's last 35 bytes (each a
//! kind byte, a version and a generation, the owner, the twin flag and a
//! damaged slot's root version taken from bits of the kind byte; then a
//! byte for the last writer): never panics, and agrees with the table of section 22 row
//! by row: a newer format or a deciding slot leaves no root; of two usable
//! roots, the higher version, then generation, with no report, and a tie
//! is a fork; one usable root is used and always reported; opposite a
//! slot whose root decoded but whose tree is damaged, `Lost` naming that
//! root's version when it is newer, else `NoneLost`; opposite another
//! damaged slot, `NoneLost` for a twin's partner or a lower generation,
//! `Lost` for a higher one, else `PossiblyLost`, naming the version one
//! above; the cause is `UncleanStop` only opposite a damaged slot whose
//! root did not decode and that the last writer wrote; with no usable
//! root, `Damaged` exactly when a slot's root decoded but its tree is
//! damaged.

#![no_main]

use libfuzzer_sys::fuzz_target;
use store_io_format::shadow::{
    Entry, Invalid, Loss, NoRoot, RollbackCause, RootParts, RootSlot, RootVerdict, Side,
    caller_capacity, decode_root, decode_shadow_header, encode_root, encode_shadow_header,
    judge_roots,
};

fn u64_at(b: &[u8]) -> u64 {
    let mut x = [0u8; 8];
    x.copy_from_slice(&b[..8]);
    u64::from_le_bytes(x)
}

fn slot(b: &[u8]) -> RootSlot {
    let (version, generation) = (u64_at(&b[1..9]), u64_at(&b[9..17]));
    match b[0] % 10 {
        0 => RootSlot::Refused,
        1 | 2 => RootSlot::Usable {
            version,
            generation,
            twin: b[0] & 0x80 != 0,
        },
        3 => RootSlot::Blank,
        4 => RootSlot::Damaged {
            generation,
            owner: u64::from(b[0] >> 6 & 1),
            version: (b[0] & 0x80 != 0).then_some(version),
        },
        5 => RootSlot::Invalid(Invalid::Released),
        6 => RootSlot::Invalid(Invalid::Mismatch),
        7 => RootSlot::Invalid(Invalid::Undecodable),
        8 => RootSlot::Invalid(Invalid::Extents),
        _ => RootSlot::Unreadable,
    }
}

fn check_judge(tail: &[u8]) {
    let (a, b) = (slot(&tail[..17]), slot(&tail[17..34]));
    let last = match tail[34] % 3 {
        0 => None,
        w => Some(u64::from(w - 1)),
    };
    let got = judge_roots(a, b, last);
    let usable = |s: RootSlot| match s {
        RootSlot::Usable {
            version,
            generation,
            twin,
        } => Some((version, generation, twin)),
        _ => None,
    };
    if a == RootSlot::Refused || b == RootSlot::Refused {
        assert_eq!(got, RootVerdict::Unavailable(NoRoot::Refused));
        return;
    }
    for s in [a, b] {
        if let RootSlot::Invalid(w) = s {
            assert_eq!(got, RootVerdict::Unavailable(NoRoot::Invalid(w)));
            return;
        }
    }
    match (usable(a), usable(b)) {
        (Some(x), Some(y)) => {
            let (x, y) = ((x.0, x.1), (y.0, y.1));
            let want = if x == y {
                RootVerdict::Unavailable(NoRoot::Fork)
            } else {
                RootVerdict::Use {
                    side: if x > y { Side::A } else { Side::B },
                    rollback: None,
                }
            };
            assert_eq!(got, want, "two usable roots");
        }
        (None, None) => {
            let damaged = |s| {
                matches!(
                    s,
                    RootSlot::Damaged {
                        version: Some(_),
                        ..
                    }
                )
            };
            let want = if damaged(a) || damaged(b) {
                NoRoot::Damaged
            } else {
                NoRoot::Unreadable
            };
            assert_eq!(got, RootVerdict::Unavailable(want), "no usable root");
        }
        (ua, ub) => {
            let (side, (version, generation, twin), other) = match (ua, ub) {
                (Some(x), _) => (Side::A, x, b),
                (_, Some(y)) => (Side::B, y, a),
                _ => return,
            };
            let RootVerdict::Use {
                side: used,
                rollback,
            } = got
            else {
                panic!("a lone usable root refused");
            };
            assert_eq!(used, side, "the lone usable root not used");
            let r = rollback.expect("a lone usable root not reported");
            {
                let cause = match other {
                    RootSlot::Damaged {
                        owner,
                        version: None,
                        ..
                    } if last == Some(owner) => RollbackCause::UncleanStop,
                    _ => RollbackCause::Decayed,
                };
                assert_eq!(r.cause, cause, "cause wrong");
                let next = version.saturating_add(1);
                let want = match other {
                    RootSlot::Damaged {
                        version: Some(v), ..
                    } => {
                        if v > version {
                            Loss::Lost(v)
                        } else {
                            Loss::NoneLost
                        }
                    }
                    RootSlot::Damaged { generation: g, .. }
                        if twin && Some(g) == generation.checked_add(1) =>
                    {
                        Loss::NoneLost
                    }
                    RootSlot::Damaged { generation: g, .. } if g > generation => Loss::Lost(next),
                    RootSlot::Damaged { generation: g, .. } if g < generation => Loss::NoneLost,
                    _ => Loss::PossiblyLost(next),
                };
                assert_eq!(r.loss, want, "loss wrong");
            }
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() >= 35 {
        check_judge(&data[data.len() - 35..]);
    }
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    if mode & 0x40 != 0 {
        let log2_block = 12 + (mode & 0x3F) % 5;
        if let Ok(h) = decode_shadow_header(rest, log2_block) {
            let mut out = vec![0u8; rest.len()];
            let n =
                encode_shadow_header(&h, log2_block, &mut out).expect("an accepted header encodes");
            assert_eq!(&out[..n], rest, "header not canonical");
        }
        return;
    }
    let log2_block = 12 + mode % 5;
    let (extent_len, root) = if mode & 0x80 != 0 {
        let len = rest.get(16..25).map_or(0, |f| {
            let physical = u64::from(u32::from_le_bytes([f[4], f[5], f[6], f[7]]));
            physical.checked_shl(u32::from(f[8]) & 63).unwrap_or(0)
        });
        (len, rest)
    } else {
        let Some((len, root)) = rest.split_first_chunk::<8>() else {
            return;
        };
        (u64::from_le_bytes(*len), root)
    };
    let Ok(r) = decode_root(root, log2_block, extent_len) else {
        return;
    };
    let g = r.geometry();
    let cap = caller_capacity(log2_block, g.dir_pages()).expect("an accepted root fits its slot");
    assert!(r.caller().len() <= cap, "caller bytes past the slot");
    let dirs: Vec<Entry> = (0..g.dir_pages())
        .map(|d| r.dir(d).expect("each directory entry is there"))
        .collect();
    for e in &dirs {
        assert!(
            e.version <= r.version(),
            "a directory entry newer than its root"
        );
        assert!(
            !e.written() || e.physical < g.physical(),
            "a directory entry past N"
        );
    }
    let mut out = vec![0u8; root.len()];
    let n = encode_root(
        &RootParts {
            version: r.version(),
            log_position: r.log_position(),
            twin: r.twin(),
            geometry: g,
            dirs: &dirs,
            caller: r.caller(),
        },
        log2_block,
        &mut out,
    )
    .expect("an accepted root encodes");
    assert_eq!(&out[..n], root, "root not canonical");
});
