//! CRC-32C (Castagnoli), the checksum of every store-io header.
//!
//! Parameters: polynomial 0x1EDC6F41 (reflected 0x82F63B78), initial value and
//! final XOR 0xFFFFFFFF, reflected input and output. Check value: the CRC of
//! the ASCII bytes `123456789` is `0xE306_9283`.
//!
//! Four implementations compute identical results:
//!
//! - **x86-64 with AVX-512 and VPCLMULQDQ** (D-192), 512 bytes and longer:
//!   carry-less multiplication folding, sixteen 128-bit lanes in four
//!   512-bit registers, 256 bytes a step, reduced to 32 bits by the `crc32`
//!   instruction: about twice the rate of the three streams below. Built
//!   by Rust 1.89 or later only (its intrinsics; `build.rs` sets the cfg
//!   `store_io_vpclmul`).
//! - **x86-64 with SSE4.2**: the `crc32` instruction on three interleaved
//!   streams, recombined with precomputed "shift by N zero bytes" tables
//!   (Mark Adler's method). Three independent streams hide the instruction's
//!   three-cycle latency.
//! - **AArch64 with the CRC extension**: the `crc32cx` instruction, same
//!   three-stream structure.
//! - **Portable fallback**: slicing-by-8 tables, used on every other target
//!   and when the CPU lacks the instruction.
//!
//! The hardware path is chosen at run time by CPU feature detection, so one
//! binary is correct everywhere. Every table is computed at compile time.

/// Reflected CRC-32C polynomial.
const POLY: u32 = 0x82F6_3B78;

/// Length of each of the three streams in the long interleaved loop.
const LONG: usize = 8192;

/// Length of each of the three streams in the short interleaved loop.
const SHORT: usize = 256;

/// Computes the CRC-32C of `data`.
///
/// # Examples
///
/// ```
/// use store_io_format::crc32c::crc32c;
/// assert_eq!(crc32c(b"123456789"), 0xE306_9283);
/// assert_eq!(crc32c(b""), 0);
/// ```
#[inline]
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_append(0, data)
}

/// Extends a CRC-32C value with more data.
///
/// `crc32c_append(crc32c(a), b)` equals `crc32c` of `a` followed by `b`, so a
/// checksum can be computed over data held in separate buffers.
///
/// # Examples
///
/// ```
/// use store_io_format::crc32c::{crc32c, crc32c_append};
/// let whole = crc32c(b"hello world");
/// assert_eq!(crc32c_append(crc32c(b"hello "), b"world"), whole);
/// ```
#[inline]
#[must_use]
pub fn crc32c_append(crc: u32, data: &[u8]) -> u32 {
    !update(!crc, data)
}

/// The CRC-32C of `a` followed by `b`, from `crc32c(a)`, `crc32c(b)` and
/// `b`'s length alone: checksums computed apart (on other threads, in any
/// order) join without reading the bytes again.
///
/// Costs one multiplication modulo the polynomial (a 32-step loop) per set
/// bit of `len_b`, plus one: well under a microsecond for any length, and
/// a few dozen steps for a power of two.
///
/// # Examples
///
/// ```
/// use store_io_format::crc32c::{crc32c, crc32c_combine};
/// let (a, b) = (b"hello ", b"world");
/// let joined = crc32c_combine(crc32c(a), crc32c(b), b.len() as u64);
/// assert_eq!(joined, crc32c(b"hello world"));
/// ```
#[must_use]
pub fn crc32c_combine(crc_a: u32, crc_b: u32, len_b: u64) -> u32 {
    // The CRC is linear in its register: appending `b` to `a` shifts `a`'s
    // value by `len_b` zero bytes and adds `b`'s. The initial and final
    // inversions cancel in the sum, so the stored values combine as they are.
    mult_mod_p(x_pow_8n_u64(len_b), crc_a) ^ crc_b
}

/// Updates a raw (pre-inverted) CRC register with `data`, choosing the fastest
/// implementation the CPU supports.
#[inline]
fn update(reg: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        #[cfg(store_io_vpclmul)]
        if data.len() >= wide::MIN && wide::available() {
            // SAFETY: `wide::available` detected every feature `wide::update`
            // is compiled for on this CPU, its only precondition.
            return unsafe { wide::update(reg, data) };
        }
        if std::arch::is_x86_feature_detected!("sse4.2") {
            // SAFETY: the `sse4.2` target feature was detected on this CPU just
            // above, which is the only precondition of `x86::update`.
            return unsafe { x86::update(reg, data) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("crc") {
            // SAFETY: the `crc` target feature was detected on this CPU just
            // above, which is the only precondition of `arm::update`.
            return unsafe { arm::update(reg, data) };
        }
    }
    portable::update(reg, data)
}

// ---------------------------------------------------------------------------
// Shift tables: multiplying a register by x^(8n) mod P, i.e. appending n zero
// bytes, as four table lookups. Built at compile time.
// ---------------------------------------------------------------------------

/// Multiplies `a` by `b` modulo the CRC polynomial (reflected bit order).
const fn mult_mod_p(a: u32, mut b: u32) -> u32 {
    let mut m: u32 = 1 << 31;
    let mut p: u32 = 0;
    loop {
        if a & m != 0 {
            p ^= b;
            if a & (m - 1) == 0 {
                break;
            }
        }
        m >>= 1;
        b = if b & 1 != 0 { (b >> 1) ^ POLY } else { b >> 1 };
        if m == 0 {
            break;
        }
    }
    p
}

/// `X2N[k]` = x^(2^k) mod P (reflected), for every exponent bit of
/// 8 * `len` with `len` any `u64` (bits 3 to 66).
const X2N: [u32; 67] = {
    let mut t = [0u32; 67];
    // x^1 is 1 << 30 in reflected order.
    let mut p: u32 = 1 << 30;
    t[0] = p;
    let mut k = 1;
    while k < 67 {
        p = mult_mod_p(p, p);
        t[k] = p;
        k += 1;
    }
    t
};

/// Returns x^(8 * `bytes`) mod P (reflected), by square-and-multiply.
const fn x_pow_8n(bytes: usize) -> u32 {
    x_pow_8n_u64(bytes as u64)
}

/// [`x_pow_8n`] for any `u64` length, from [`X2N`].
const fn x_pow_8n_u64(bytes: u64) -> u32 {
    // exponent = 8 * bytes = bytes << 3, so the walk starts at X2N[3].
    let mut result: u32 = 1 << 31; // x^0
    let mut n = bytes;
    let mut idx = 3;
    while n != 0 {
        if n & 1 != 0 {
            result = mult_mod_p(X2N[idx], result);
        }
        n >>= 1;
        idx += 1;
    }
    result
}

/// Builds the four byte-lane tables that multiply a register by x^(8 * bytes).
const fn shift_table(bytes: usize) -> [[u32; 256]; 4] {
    let op = x_pow_8n(bytes);
    let mut t = [[0u32; 256]; 4];
    let mut n = 0;
    while n < 256 {
        let v = n as u32;
        t[0][n] = mult_mod_p(op, v);
        t[1][n] = mult_mod_p(op, v << 8);
        t[2][n] = mult_mod_p(op, v << 16);
        t[3][n] = mult_mod_p(op, v << 24);
        n += 1;
    }
    t
}

/// Shift tables for the long (8 KiB per stream) interleaved loop.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
static SHIFT_LONG: [[u32; 256]; 4] = shift_table(LONG);

/// Shift tables for the short (256 B per stream) interleaved loop.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
static SHIFT_SHORT: [[u32; 256]; 4] = shift_table(SHORT);

/// Applies a shift table to a register.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn shift(table: &[[u32; 256]; 4], reg: u32) -> u32 {
    table[0][(reg & 0xFF) as usize]
        ^ table[1][((reg >> 8) & 0xFF) as usize]
        ^ table[2][((reg >> 16) & 0xFF) as usize]
        ^ table[3][(reg >> 24) as usize]
}

/// Reads eight little-endian bytes. Callers guarantee `bytes.len() >= 8`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline(always)]
fn le_u64(bytes: &[u8]) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(word)
}

/// Generates the three-stream hardware update for one architecture from its
/// 8-byte and 1-byte CRC instructions.
///
/// The generated function is `unsafe` and carries `#[target_feature]` so it
/// compiles on the 1.85 MSRV (safe target-feature functions arrived in 1.86);
/// `unused_unsafe` is allowed because newer toolchains treat these intrinsics
/// as safe inside a matching target-feature context.
macro_rules! interleaved_update {
    ($feature:literal, $crc64:path, $crc8:path) => {
        /// Hardware CRC register update over three interleaved streams.
        ///
        /// # Safety
        ///
        /// The caller must have verified at run time that the CPU supports
        /// the target feature this function is compiled for.
        #[target_feature(enable = $feature)]
        #[allow(unused_unsafe)]
        pub(super) unsafe fn update(mut reg: u32, mut data: &[u8]) -> u32 {
            while data.len() >= 3 * super::LONG {
                let (mut r1, mut r2) = (0u32, 0u32);
                let (a, rest) = data.split_at(super::LONG);
                let (b, rest) = rest.split_at(super::LONG);
                let (c, rest) = rest.split_at(super::LONG);
                for i in (0..super::LONG).step_by(8) {
                    // SAFETY: the target feature is enabled for this function
                    // and verified by the caller; the arguments are plain values.
                    unsafe {
                        reg = $crc64(reg, super::le_u64(&a[i..]));
                        r1 = $crc64(r1, super::le_u64(&b[i..]));
                        r2 = $crc64(r2, super::le_u64(&c[i..]));
                    }
                }
                reg = super::shift(&super::SHIFT_LONG, reg) ^ r1;
                reg = super::shift(&super::SHIFT_LONG, reg) ^ r2;
                data = rest;
            }
            while data.len() >= 3 * super::SHORT {
                let (mut r1, mut r2) = (0u32, 0u32);
                let (a, rest) = data.split_at(super::SHORT);
                let (b, rest) = rest.split_at(super::SHORT);
                let (c, rest) = rest.split_at(super::SHORT);
                for i in (0..super::SHORT).step_by(8) {
                    // SAFETY: as above.
                    unsafe {
                        reg = $crc64(reg, super::le_u64(&a[i..]));
                        r1 = $crc64(r1, super::le_u64(&b[i..]));
                        r2 = $crc64(r2, super::le_u64(&c[i..]));
                    }
                }
                reg = super::shift(&super::SHIFT_SHORT, reg) ^ r1;
                reg = super::shift(&super::SHIFT_SHORT, reg) ^ r2;
                data = rest;
            }
            let mut words = data.chunks_exact(8);
            for w in &mut words {
                // SAFETY: as above.
                reg = unsafe { $crc64(reg, super::le_u64(w)) };
            }
            for &byte in words.remainder() {
                // SAFETY: as above.
                reg = unsafe { $crc8(reg, byte) };
            }
            reg
        }
    };
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    /// 8-byte step: `_mm_crc32_u64` keeps the register in the low 32 bits.
    ///
    /// # Safety
    ///
    /// Requires SSE4.2.
    #[inline]
    #[target_feature(enable = "sse4.2")]
    #[allow(unused_unsafe)]
    unsafe fn crc64(reg: u32, word: u64) -> u32 {
        // SAFETY: SSE4.2 is enabled for this function and required of callers.
        // The instruction zero-extends a 32-bit result, so the cast is exact.
        unsafe { std::arch::x86_64::_mm_crc32_u64(u64::from(reg), word) as u32 }
    }

    /// 1-byte step.
    ///
    /// # Safety
    ///
    /// Requires SSE4.2.
    #[inline]
    #[target_feature(enable = "sse4.2")]
    #[allow(unused_unsafe)]
    unsafe fn crc8(reg: u32, byte: u8) -> u32 {
        // SAFETY: SSE4.2 is enabled for this function and required of callers.
        unsafe { std::arch::x86_64::_mm_crc32_u8(reg, byte) }
    }

    interleaved_update!("sse4.2", crc64, crc8);
}

/// Carry-less multiplication folding on 512-bit registers (D-192).
///
/// The data's polynomial is folded 256 bytes a step: each of its sixteen
/// 128-bit lanes (four per register) is moved one step ahead, multiplied by
/// x^2048 modulo P, and the next 256 bytes added. A lane's two 64-bit halves
/// are multiplied apart (VPCLMULQDQ): with its low half (the earlier bytes)
/// by x^(n + 32) mod P and its high half by x^(n - 32) mod P, each reflected
/// and shifted left one bit, the 33-bit constants of [`k`], their product is
/// the lane moved `n` bits ahead in 128 bits, its terms of degree 127 and
/// above none. At the end the four registers fold into one (by 192, 128 and
/// 64 bytes), its four lanes into one (by 48, 32 and 16 bytes), and that
/// lane's 16 bytes, a message of their own, are reduced to the register by
/// the `crc32` instruction from 0; the bytes past the last whole step (at
/// most 255) go to the `crc32` streams. The initial register is added to
/// the first four bytes (the CRC is linear in it).
#[cfg(all(target_arch = "x86_64", store_io_vpclmul))]
// Built by Rust 1.89 or later only (`build.rs`): its intrinsics are stable
// from there.
#[clippy::msrv = "1.89"]
mod wide {
    use std::arch::x86_64::{
        __m128i, __m512i, _mm_clmulepi64_si128, _mm_crc32_u64, _mm_cvtsi32_si128,
        _mm_cvtsi128_si64, _mm_extract_epi64, _mm_set_epi64x, _mm_xor_si128,
        _mm512_clmulepi64_epi128, _mm512_extracti32x4_epi32, _mm512_loadu_si512, _mm512_set_epi64,
        _mm512_xor_si512, _mm512_zextsi128_si512,
    };

    /// The shortest data folded: below it the `crc32` streams are as fast
    /// or faster (D-192).
    pub(super) const MIN: usize = 512;

    /// A step: each register's next 64 bytes, four registers.
    const STEP: usize = 256;

    /// The multipliers moving a lane `bits` ahead: x^(bits + 32) mod P for
    /// its low half, x^(bits - 32) mod P for its high half, reflected and
    /// shifted left one bit.
    #[allow(clippy::cast_possible_wrap)]
    const fn k(bits: usize) -> (i64, i64) {
        let lo = (super::x_pow_8n((bits + 32) / 8) as u64) << 1;
        let hi = (super::x_pow_8n((bits - 32) / 8) as u64) << 1;
        (lo as i64, hi as i64)
    }

    /// A lane moved one step ahead.
    const AHEAD: (i64, i64) = k(8 * STEP);
    /// Registers 0, 1 and 2 moved to register 3's place.
    const REGS: [(i64, i64); 3] = [k(8 * 192), k(8 * 128), k(8 * 64)];
    /// The last register's lanes 0, 1 and 2 moved to lane 3's place.
    const LANES: [(i64, i64); 3] = [k(8 * 48), k(8 * 32), k(8 * 16)];

    /// Whether this CPU runs [`update`].
    pub(super) fn available() -> bool {
        std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("vpclmulqdq")
            && std::arch::is_x86_feature_detected!("pclmulqdq")
            && std::arch::is_x86_feature_detected!("sse4.2")
    }

    /// `c` in each of a register's four lanes.
    #[inline]
    #[target_feature(enable = "avx512f")]
    fn splat(c: (i64, i64)) -> __m512i {
        _mm512_set_epi64(c.1, c.0, c.1, c.0, c.1, c.0, c.1, c.0)
    }

    /// Each lane of `x` moved ahead by the multipliers `k` holds.
    #[inline]
    #[target_feature(enable = "avx512f,vpclmulqdq")]
    fn ahead(x: __m512i, k: __m512i) -> __m512i {
        _mm512_xor_si512(
            _mm512_clmulepi64_epi128::<0x00>(x, k),
            _mm512_clmulepi64_epi128::<0x11>(x, k),
        )
    }

    /// One lane moved ahead by `c`.
    #[inline]
    #[target_feature(enable = "pclmulqdq,sse2")]
    fn ahead_one(x: __m128i, c: (i64, i64)) -> __m128i {
        let k = _mm_set_epi64x(c.1, c.0);
        _mm_xor_si128(
            _mm_clmulepi64_si128::<0x00>(x, k),
            _mm_clmulepi64_si128::<0x11>(x, k),
        )
    }

    /// Updates a raw CRC register with `data` (any length: shorter than
    /// [`MIN`] goes to the `crc32` streams).
    ///
    /// # Safety
    ///
    /// The CPU must support AVX-512F, VPCLMULQDQ, PCLMULQDQ and SSE4.2
    /// ([`available`]).
    #[target_feature(enable = "avx512f,vpclmulqdq,pclmulqdq,sse4.2")]
    #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
    pub(super) unsafe fn update(reg: u32, data: &[u8]) -> u32 {
        if data.len() < MIN {
            // SAFETY: SSE4.2 is enabled here and required of callers.
            return unsafe { super::x86::update(reg, data) };
        }
        let load = |at: usize| {
            let bytes = &data[at..at + 64];
            // SAFETY: `bytes` is 64 bytes, the load's width; it has no
            // alignment requirement. AVX-512F is enabled here.
            unsafe { _mm512_loadu_si512(bytes.as_ptr().cast()) }
        };
        let (mut a, mut b, mut c, mut d) = (load(0), load(64), load(128), load(192));
        a = _mm512_xor_si512(a, _mm512_zextsi128_si512(_mm_cvtsi32_si128(reg as i32)));
        let k = splat(AHEAD);
        let mut at = STEP;
        while data.len() - at >= STEP {
            a = _mm512_xor_si512(ahead(a, k), load(at));
            b = _mm512_xor_si512(ahead(b, k), load(at + 64));
            c = _mm512_xor_si512(ahead(c, k), load(at + 128));
            d = _mm512_xor_si512(ahead(d, k), load(at + 192));
            at += STEP;
        }
        d = _mm512_xor_si512(d, ahead(a, splat(REGS[0])));
        d = _mm512_xor_si512(d, ahead(b, splat(REGS[1])));
        d = _mm512_xor_si512(d, ahead(c, splat(REGS[2])));
        let mut lane = _mm512_extracti32x4_epi32::<3>(d);
        lane = _mm_xor_si128(lane, ahead_one(_mm512_extracti32x4_epi32::<0>(d), LANES[0]));
        lane = _mm_xor_si128(lane, ahead_one(_mm512_extracti32x4_epi32::<1>(d), LANES[1]));
        lane = _mm_xor_si128(lane, ahead_one(_mm512_extracti32x4_epi32::<2>(d), LANES[2]));
        let lo = _mm_cvtsi128_si64(lane) as u64;
        let hi = _mm_extract_epi64::<1>(lane) as u64;
        // The `crc32` instruction zero-extends a 32-bit result.
        let r = _mm_crc32_u64(_mm_crc32_u64(0, lo), hi) as u32;
        // SAFETY: SSE4.2 is enabled here and required of callers.
        unsafe { super::x86::update(r, &data[at..]) }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    /// 8-byte step.
    ///
    /// # Safety
    ///
    /// Requires the AArch64 CRC extension.
    #[inline]
    #[target_feature(enable = "crc")]
    #[allow(unused_unsafe)]
    unsafe fn crc64(reg: u32, word: u64) -> u32 {
        // SAFETY: the CRC extension is enabled for this function and required
        // of callers.
        unsafe { std::arch::aarch64::__crc32cd(reg, word) }
    }

    /// 1-byte step.
    ///
    /// # Safety
    ///
    /// Requires the AArch64 CRC extension.
    #[inline]
    #[target_feature(enable = "crc")]
    #[allow(unused_unsafe)]
    unsafe fn crc8(reg: u32, byte: u8) -> u32 {
        // SAFETY: as above.
        unsafe { std::arch::aarch64::__crc32cb(reg, byte) }
    }

    interleaved_update!("crc", crc64, crc8);
}

/// Slicing-by-8 software implementation, used on targets without CRC
/// instructions and as the reference the hardware paths are tested against.
pub(crate) mod portable {
    use super::POLY;

    /// `TABLES[k][b]`: the CRC contribution of byte `b` followed by `k` zero bytes.
    static TABLES: [[u32; 256]; 8] = build_tables();

    const fn build_tables() -> [[u32; 256]; 8] {
        let mut t = [[0u32; 256]; 8];
        let mut n = 0;
        while n < 256 {
            let mut c = n as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
                k += 1;
            }
            t[0][n] = c;
            n += 1;
        }
        let mut n = 0;
        while n < 256 {
            let mut k = 1;
            while k < 8 {
                let prev = t[k - 1][n];
                t[k][n] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
                k += 1;
            }
            n += 1;
        }
        t
    }

    /// Software CRC register update.
    pub(crate) fn update(mut reg: u32, data: &[u8]) -> u32 {
        let mut chunks = data.chunks_exact(8);
        for c in &mut chunks {
            let lo = reg ^ u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            reg = TABLES[7][(lo & 0xFF) as usize]
                ^ TABLES[6][((lo >> 8) & 0xFF) as usize]
                ^ TABLES[5][((lo >> 16) & 0xFF) as usize]
                ^ TABLES[4][(lo >> 24) as usize]
                ^ TABLES[3][c[4] as usize]
                ^ TABLES[2][c[5] as usize]
                ^ TABLES[1][c[6] as usize]
                ^ TABLES[0][c[7] as usize];
        }
        for &b in chunks.remainder() {
            reg = (reg >> 8) ^ TABLES[0][((reg ^ u32::from(b)) & 0xFF) as usize];
        }
        reg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(data: &[u8]) -> u32 {
        !portable::update(!0, data)
    }

    /// Bit-at-a-time definition, independent of every table.
    fn bitwise(data: &[u8]) -> u32 {
        let mut reg = !0u32;
        for &b in data {
            reg ^= u32::from(b);
            for _ in 0..8 {
                reg = if reg & 1 != 0 {
                    (reg >> 1) ^ POLY
                } else {
                    reg >> 1
                };
            }
        }
        !reg
    }

    #[test]
    fn test_crc32c_check_value_matches_standard() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn test_crc32c_rfc3720_vectors_match() {
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xFFu8; 32]), 0x62A8_AB43);
        let inc: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c(&inc), 0x46DD_794E);
        let dec: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c(&dec), 0x113F_DB5C);
    }

    #[test]
    fn test_crc32c_empty_is_zero() {
        assert_eq!(crc32c(&[]), 0);
    }

    #[test]
    fn test_crc32c_every_length_and_offset_matches_bitwise() {
        // Covers every tail length, every alignment, and both interleave
        // thresholds (3 * SHORT and 3 * LONG) on either side.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let buf: Vec<u8> = (0..(3 * LONG + 3 * SHORT + 64))
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        let lens = [
            0,
            1,
            7,
            8,
            9,
            63,
            64,
            255,
            3 * SHORT - 1,
            3 * SHORT,
            3 * SHORT + 1,
            3 * LONG - 1,
            3 * LONG,
            3 * LONG + 1,
            3 * LONG + 3 * SHORT + 9,
        ];
        for off in 0..9 {
            for &len in &lens {
                if off + len > buf.len() {
                    continue;
                }
                let s = &buf[off..off + len];
                let want = bitwise(s);
                assert_eq!(crc32c(s), want, "dispatch off={off} len={len}");
                assert_eq!(reference(s), want, "portable off={off} len={len}");
            }
        }
    }

    #[test]
    fn test_crc32c_append_equals_whole_for_every_split() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 + 7) as u8).collect();
        let whole = crc32c(&data);
        for split in [0, 1, 7, 8, 100, 768, 999, 1000] {
            let (a, b) = data.split_at(split);
            assert_eq!(crc32c_append(crc32c(a), b), whole, "split {split}");
        }
    }

    #[test]
    fn test_crc32c_combine_equals_whole_for_every_split() {
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 131 + 17) as u8).collect();
        let whole = crc32c(&data);
        for split in [0, 1, 2, 7, 8, 9, 255, 256, 257, 1024, 2047, 2999, 3000] {
            let (a, b) = data.split_at(split);
            let joined = crc32c_combine(crc32c(a), crc32c(b), b.len() as u64);
            assert_eq!(joined, whole, "split {split}");
        }
    }

    #[test]
    fn test_crc32c_combine_joins_many_parts_in_order() {
        let data: Vec<u8> = (0..(1u32 << 20) + 4099)
            .map(|i| (i ^ (i >> 7)) as u8)
            .collect();
        let whole = crc32c(&data);
        // Parts of uneven sizes, joined left to right.
        let mut acc = 0;
        let mut at = 0;
        for (k, step) in [1usize, 4096, 65_536, 3, 262_144, 511, 700_000]
            .iter()
            .cycle()
            .enumerate()
        {
            if at == data.len() {
                break;
            }
            let end = (at + step).min(data.len());
            let part = &data[at..end];
            acc = if k == 0 {
                crc32c(part)
            } else {
                crc32c_combine(acc, crc32c(part), part.len() as u64)
            };
            at = end;
        }
        assert_eq!(acc, whole);
    }

    #[test]
    fn test_crc32c_combine_with_empty_parts_is_the_other() {
        let c = crc32c(b"store-io");
        assert_eq!(crc32c_combine(c, crc32c(b""), 0), c);
        assert_eq!(crc32c_combine(crc32c(b""), c, 8), c);
    }

    #[test]
    fn test_x_pow_8n_matches_appending_zero_bytes_for_large_lengths() {
        // x^(8n) by the table against the slow walk of squarings (the
        // table's own definition), for lengths up to the top bit of u64.
        let slow = |n: u64| {
            let mut r: u32 = 1 << 31;
            let mut sq: u32 = 1 << 30;
            let mut e = u128::from(n) << 3;
            while e != 0 {
                if e & 1 != 0 {
                    r = mult_mod_p(sq, r);
                }
                sq = mult_mod_p(sq, sq);
                e >>= 1;
            }
            r
        };
        for n in [
            0,
            1,
            3,
            4096,
            1 << 20,
            (1 << 40) + 5,
            u64::MAX >> 3,
            u64::MAX,
        ] {
            assert_eq!(x_pow_8n_u64(n), slow(n), "n {n}");
        }
    }

    #[test]
    fn test_shift_table_equals_appending_zero_bytes() {
        for reg in [0u32, 1, 0xDEAD_BEEF, 0xFFFF_FFFF, 0x8000_0001] {
            let via_zeros = portable::update(reg, &[0u8; SHORT]);
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            assert_eq!(shift(&SHIFT_SHORT, reg), via_zeros);
            let _ = via_zeros;
        }
    }
}

#[cfg(all(test, target_arch = "x86_64", store_io_vpclmul))]
mod wide_tests {
    use super::{portable, wide};

    fn data(len: usize) -> Vec<u8> {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect()
    }

    /// Whether this CPU runs the 512-bit path, for `dev/tools/mutate.py`
    /// (which skips its entries elsewhere).
    #[test]
    #[ignore = "a report, run on its own"]
    #[allow(clippy::print_stdout)]
    fn report_wide() {
        println!(
            "crc32c wide: {}",
            if wide::available() { "yes" } else { "no" }
        );
    }

    /// The 512-bit path against the portable tables (themselves checked
    /// against the bitwise definition): every length to past three steps
    /// beyond `MIN`, at several alignments and initial registers, and long
    /// lengths around whole steps; nothing on a CPU without it.
    #[test]
    fn test_wide_matches_portable_for_every_length() {
        if !wide::available() {
            return;
        }
        let buf = data((1 << 20) + 300);
        for (off, reg) in [(0, 0u32), (1, !0), (7, 0xDEAD_BEEF), (63, 0x0123_4567)] {
            for len in 0..=wide::MIN + 3 * 256 + 64 {
                let s = &buf[off..off + len];
                // SAFETY: `available` was true above.
                let got = unsafe { wide::update(reg, s) };
                assert_eq!(got, portable::update(reg, s), "off {off} len {len}");
            }
        }
        for len in [
            4095,
            4096,
            4097,
            65_536 + 13,
            1 << 20,
            (1 << 20) + 255,
            (1 << 20) + 256,
        ] {
            let s = &buf[3..3 + len];
            // SAFETY: as above.
            let got = unsafe { wide::update(0x5A5A_5A5A, s) };
            assert_eq!(got, portable::update(0x5A5A_5A5A, s), "len {len}");
        }
    }

    /// Through the public functions too: a CRC appended in parts that
    /// take either path equals the whole's.
    #[test]
    fn test_wide_parts_append_to_the_whole() {
        let buf = data(3 * 4096 + 77);
        let whole = super::crc32c(&buf);
        assert_eq!(whole, !portable::update(!0, &buf));
        for cut in [0, 1, 511, 512, 513, 4096, 8191, 3 * 4096] {
            let (a, b) = buf.split_at(cut);
            assert_eq!(
                super::crc32c_append(super::crc32c(a), b),
                whole,
                "cut {cut}"
            );
        }
    }
}
