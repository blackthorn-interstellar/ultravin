//! Cross-platform SIMD kernels for VIN validation, pattern/byte scanning,
//! UTF-8 classification, and columnar run fills.
//!
//! Pure Rust via `std::arch` — no C/asm build steps, so every cross-compile
//! target stays plain-gcc buildable:
//! - `aarch64`: NEON (mandatory in the base ABI on macOS, Linux, musl, Windows)
//! - `x86_64`: SSE2 baseline, plus runtime-dispatched SSSE3 / AVX2
//! - everything else (`x86`, `armv7`, `s390x`, `ppc64le`, `riscv64`): scalar
//!   fallback (with LLVM auto-vectorization where applicable)
//!
//! Every `*_scalar` helper stays compiled unconditionally so unit tests on any
//! host differentially verify `simd(x) == scalar(x)`.

/// Transliteration value (`0..=9`) for valid default VIN characters
/// (`[0-9A-HJ-NPR-Z]`), and `0x80` for everything else.
const TRANSLIT: [u8; 256] = {
    let mut t = [0x80u8; 256];
    let mut b = b'0';
    while b <= b'9' {
        t[b as usize] = b - b'0';
        b += 1;
    }
    t[b'A' as usize] = 1;
    t[b'J' as usize] = 1;
    t[b'B' as usize] = 2;
    t[b'K' as usize] = 2;
    t[b'S' as usize] = 2;
    t[b'C' as usize] = 3;
    t[b'L' as usize] = 3;
    t[b'T' as usize] = 3;
    t[b'D' as usize] = 4;
    t[b'M' as usize] = 4;
    t[b'U' as usize] = 4;
    t[b'E' as usize] = 5;
    t[b'N' as usize] = 5;
    t[b'V' as usize] = 5;
    t[b'F' as usize] = 6;
    t[b'W' as usize] = 6;
    t[b'G' as usize] = 7;
    t[b'P' as usize] = 7;
    t[b'X' as usize] = 7;
    t[b'H' as usize] = 8;
    t[b'Y' as usize] = 8;
    t[b'R' as usize] = 9;
    t[b'Z' as usize] = 9;
    t
};

/// `translit(c) + 1` (`1..=10`) for bytes `b'0'..=b'Z'` indexed by
/// `c.wrapping_sub(b'0')`; `0` for invalid characters (I/O/Q, punctuation, tail).
/// Sized to 48 bytes for NEON `vqtbl3q_u8` (indices >= 48 yield `0`).
#[cfg(target_arch = "aarch64")]
const NEON_TRANSLIT_P1: [u8; 48] = {
    let mut t = [0u8; 48];
    let mut i = 0;
    while i < 48 {
        let v = TRANSLIT[b'0' as usize + i];
        if v < 0x80 {
            t[i] = v + 1;
        }
        i += 1;
    }
    t
};

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
const WEIGHTS_16: [u8; 16] = [8, 7, 6, 5, 4, 3, 2, 10, 0, 9, 8, 7, 6, 5, 4, 3];

/// Validate a 17-byte VIN against default/MY/positions-15-17-digit classes and
/// return its check-digit weighted sum (`0..=801`), or `None` if any byte fails
/// validation.
///
/// Matches the `fVINCheckDigit*` rules excluding the comma-as-`-1` quirk and
/// the WMI-dependent positions 13/14 digit checks (callers check those).
#[inline]
pub(crate) fn vin_weighted_sum_17(b: &[u8; 17]) -> Option<u16> {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the base aarch64 ABI.
        unsafe { vin_weighted_sum_17_neon(b) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: SSSE3 support was just verified at runtime.
            return unsafe { vin_weighted_sum_17_ssse3(b) };
        }
        vin_weighted_sum_17_scalar(b)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        vin_weighted_sum_17_scalar(b)
    }
}

#[cfg(any(test, not(target_arch = "aarch64")))]
#[inline]
pub(crate) fn vin_weighted_sum_17_scalar(b: &[u8; 17]) -> Option<u16> {
    let t0 = TRANSLIT[b[0] as usize];
    let t1 = TRANSLIT[b[1] as usize];
    let t2 = TRANSLIT[b[2] as usize];
    let t3 = TRANSLIT[b[3] as usize];
    let t4 = TRANSLIT[b[4] as usize];
    let t5 = TRANSLIT[b[5] as usize];
    let t6 = TRANSLIT[b[6] as usize];
    let t7 = TRANSLIT[b[7] as usize];
    let t8 = TRANSLIT[b[8] as usize];
    let t9 = TRANSLIT[b[9] as usize];
    let t10 = TRANSLIT[b[10] as usize];
    let t11 = TRANSLIT[b[11] as usize];
    let t12 = TRANSLIT[b[12] as usize];
    let t13 = TRANSLIT[b[13] as usize];
    let t14 = TRANSLIT[b[14] as usize];
    let t15 = TRANSLIT[b[15] as usize];
    let t16 = TRANSLIT[b[16] as usize];
    let invalid =
        (t0 | t1 | t2 | t3 | t4 | t5 | t6 | t7 | t8 | t9 | t10 | t11 | t12 | t13 | t14 | t15 | t16)
            & 0x80;
    if invalid != 0
        || !crate::checkdigit::is_my_char(b[9])
        || !b[14].is_ascii_digit()
        || !b[15].is_ascii_digit()
        || !b[16].is_ascii_digit()
    {
        return None;
    }
    Some(
        8 * u16::from(t0)
            + 7 * u16::from(t1)
            + 6 * u16::from(t2)
            + 5 * u16::from(t3)
            + 4 * u16::from(t4)
            + 3 * u16::from(t5)
            + 2 * u16::from(t6)
            + 10 * u16::from(t7)
            + 9 * u16::from(t9)
            + 8 * u16::from(t10)
            + 7 * u16::from(t11)
            + 6 * u16::from(t12)
            + 5 * u16::from(t13)
            + 4 * u16::from(t14)
            + 3 * u16::from(t15)
            + 2 * u16::from(t16),
    )
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn vin_weighted_sum_17_neon(b: &[u8; 17]) -> Option<u16> {
    use std::arch::aarch64::*;
    let v = vld1q_u8(b.as_ptr());
    let idx = vsubq_u8(v, vdupq_n_u8(b'0'));
    let tbl = uint8x16x3_t(
        vld1q_u8(NEON_TRANSLIT_P1.as_ptr()),
        vld1q_u8(NEON_TRANSLIT_P1.as_ptr().add(16)),
        vld1q_u8(NEON_TRANSLIT_P1.as_ptr().add(32)),
    );
    let val_p1 = vqtbl3q_u8(tbl, idx);
    if vminvq_u8(val_p1) == 0 {
        return None;
    }
    if !b[16].is_ascii_digit() || !b[14].is_ascii_digit() || !b[15].is_ascii_digit() {
        return None;
    }
    // `val_p1 > 0` guarantees every byte in `b[0..16]` is in `[0-9A-HJ-NPR-Z]`,
    // so `b[9] - b'0'` is in `0..=42` and the only invalid model-year chars left
    // are `'0'`, `'U'`, and `'Z'`.
    const MY_INVALID_MASK: u64 = (1u64 << 0) | (1u64 << (b'U' - b'0')) | (1u64 << (b'Z' - b'0'));
    if ((MY_INVALID_MASK >> (b[9] - b'0')) & 1) != 0 {
        return None;
    }
    let vals = vsubq_u8(val_p1, vdupq_n_u8(1));
    let w = vld1q_u8(WEIGHTS_16.as_ptr());
    let prod = vmulq_u8(vals, w);
    let sum16 = vaddvq_u16(vpaddlq_u8(prod));
    Some(sum16 + 2 * u16::from(b[16] - b'0'))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn vin_weighted_sum_17_ssse3(b: &[u8; 17]) -> Option<u16> {
    use std::arch::x86_64::*;
    let v = _mm_loadu_si128(b.as_ptr().cast());
    let nibble = _mm_set1_epi8(0x0F);
    let lo = _mm_and_si128(v, nibble);
    let hi = _mm_and_si128(_mm_srli_epi16(v, 4), nibble);

    // `translit(c) + 1` for high nibbles 0x3 (`'0'..='9'`), 0x4 (`'A'..='O'`),
    // and 0x5 (`'P'..='Z'`); 0 marks invalid bytes.
    let lut3 = _mm_setr_epi8(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0, 0, 0, 0, 0, 0);
    let lut4 = _mm_setr_epi8(0, 2, 3, 4, 5, 6, 7, 8, 9, 0, 2, 3, 4, 5, 6, 0);
    let lut5 = _mm_setr_epi8(8, 0, 10, 3, 4, 5, 6, 7, 8, 9, 10, 0, 0, 0, 0, 0);

    let r3 = _mm_and_si128(
        _mm_shuffle_epi8(lut3, lo),
        _mm_cmpeq_epi8(hi, _mm_set1_epi8(3)),
    );
    let r4 = _mm_and_si128(
        _mm_shuffle_epi8(lut4, lo),
        _mm_cmpeq_epi8(hi, _mm_set1_epi8(4)),
    );
    let r5 = _mm_and_si128(
        _mm_shuffle_epi8(lut5, lo),
        _mm_cmpeq_epi8(hi, _mm_set1_epi8(5)),
    );
    let val_p1 = _mm_or_si128(_mm_or_si128(r3, r4), r5);
    if _mm_movemask_epi8(_mm_cmpeq_epi8(val_p1, _mm_setzero_si128())) != 0 {
        return None;
    }
    if !b[16].is_ascii_digit() || !b[14].is_ascii_digit() || !b[15].is_ascii_digit() {
        return None;
    }
    // `val_p1 > 0` guarantees every byte in `b[0..16]` is in `[0-9A-HJ-NPR-Z]`,
    // so `b[9] - b'0'` is in `0..=42` and the only invalid model-year chars left
    // are `'0'`, `'U'`, and `'Z'`.
    const MY_INVALID_MASK: u64 = (1u64 << 0) | (1u64 << (b'U' - b'0')) | (1u64 << (b'Z' - b'0'));
    if ((MY_INVALID_MASK >> (b[9] - b'0')) & 1) != 0 {
        return None;
    }
    let vals = _mm_sub_epi8(val_p1, _mm_set1_epi8(1));
    let w = _mm_loadu_si128(WEIGHTS_16.as_ptr().cast());
    let pairs = _mm_maddubs_epi16(vals, w);
    let s1 = _mm_hadd_epi16(pairs, _mm_setzero_si128());
    let s2 = _mm_hadd_epi16(s1, _mm_setzero_si128());
    let s3 = _mm_hadd_epi16(s2, _mm_setzero_si128());
    let sum16 = _mm_extract_epi16(s3, 0) as u16;
    Some(sum16 + 2 * u16::from(b[16] - b'0'))
}

/// True iff all 17 bytes are printable non-whitespace, non-lowercase ASCII
/// (`0x21..=0x7E` excluding `'a'..='z'`), meaning `sanitize_into` is a pure copy.
#[inline]
pub(crate) fn is_clean_vin_ascii_17(b: &[u8; 17]) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the base aarch64 ABI.
        unsafe { is_clean_vin_ascii_17_neon(b) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of the base x86_64 ABI.
        unsafe { is_clean_vin_ascii_17_sse2(b) }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        is_clean_vin_ascii_17_scalar(b)
    }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
#[inline]
pub(crate) fn is_clean_vin_ascii_17_scalar(b: &[u8; 17]) -> bool {
    b.iter()
        .all(|&c| c > 0x20 && c < 0x7F && !c.is_ascii_lowercase())
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn is_clean_vin_ascii_17_neon(b: &[u8; 17]) -> bool {
    use std::arch::aarch64::*;
    let v = vld1q_u8(b.as_ptr());
    let low = vcleq_u8(v, vdupq_n_u8(0x20));
    let high = vcgeq_u8(v, vdupq_n_u8(0x7F));
    let lower = vcltq_u8(vsubq_u8(v, vdupq_n_u8(b'a')), vdupq_n_u8(26));
    let bad = vorrq_u8(vorrq_u8(low, high), lower);
    let last = b[16];
    vmaxvq_u8(bad) == 0 && last > 0x20 && last < 0x7F && !last.is_ascii_lowercase()
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn is_clean_vin_ascii_17_sse2(b: &[u8; 17]) -> bool {
    use std::arch::x86_64::*;
    let v = _mm_loadu_si128(b.as_ptr().cast());
    let bias = _mm_set1_epi8(0x80u8 as i8);
    let vs = _mm_xor_si128(v, bias);
    let low = _mm_cmpgt_epi8(_mm_set1_epi8((0x21u8 ^ 0x80) as i8), vs);
    let high = _mm_cmpgt_epi8(vs, _mm_set1_epi8((0x7Eu8 ^ 0x80) as i8));
    let shifted = _mm_xor_si128(_mm_sub_epi8(v, _mm_set1_epi8(b'a' as i8)), bias);
    let lower = _mm_cmpgt_epi8(_mm_set1_epi8((26u8 ^ 0x80) as i8), shifted);
    let bad = _mm_or_si128(_mm_or_si128(low, high), lower);
    let last = b[16];
    _mm_movemask_epi8(bad) == 0 && last > 0x20 && last < 0x7F && !last.is_ascii_lowercase()
}

/// Classify a valid UTF-8 byte slice:
/// - `0`: pure ASCII (all bytes `< 0x80`)
/// - `1`: Latin-1 (all code points `<= 0xFF`, max byte `<= 0xC3`)
/// - `2`: wider UTF-8 (some byte `>= 0xC4`)
pub(crate) fn classify_utf8(bytes: &[u8]) -> u8 {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the base aarch64 ABI.
        unsafe { classify_utf8_neon(bytes) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was verified at runtime.
            return unsafe { classify_utf8_avx2(bytes) };
        }
        // SAFETY: SSE2 is part of the base x86_64 ABI.
        unsafe { classify_utf8_sse2(bytes) }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        classify_utf8_scalar(bytes)
    }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
pub(crate) fn classify_utf8_scalar(bytes: &[u8]) -> u8 {
    let mut kind = 0u8;
    for chunk in bytes.chunks(4096) {
        let max = chunk.iter().copied().fold(0u8, u8::max);
        if max >= 0xC4 {
            return 2;
        }
        if max >= 0x80 {
            kind = 1;
        }
    }
    kind
}

#[cfg(target_arch = "aarch64")]
unsafe fn classify_utf8_neon(bytes: &[u8]) -> u8 {
    use std::arch::aarch64::*;
    let mut kind = 0u8;
    for block in bytes.chunks(4096) {
        let mut p = block.as_ptr();
        let mut rem = block.len();
        let mut m0 = vdupq_n_u8(0);
        let mut m1 = vdupq_n_u8(0);
        let mut m2 = vdupq_n_u8(0);
        let mut m3 = vdupq_n_u8(0);
        while rem >= 64 {
            m0 = vmaxq_u8(m0, vld1q_u8(p));
            m1 = vmaxq_u8(m1, vld1q_u8(p.add(16)));
            m2 = vmaxq_u8(m2, vld1q_u8(p.add(32)));
            m3 = vmaxq_u8(m3, vld1q_u8(p.add(48)));
            p = p.add(64);
            rem -= 64;
        }
        while rem >= 16 {
            m0 = vmaxq_u8(m0, vld1q_u8(p));
            p = p.add(16);
            rem -= 16;
        }
        let m = vmaxq_u8(vmaxq_u8(m0, m1), vmaxq_u8(m2, m3));
        let mut max = vmaxvq_u8(m);
        for i in 0..rem {
            max = max.max(*p.add(i));
        }
        if max >= 0xC4 {
            return 2;
        }
        if max >= 0x80 {
            kind = 1;
        }
    }
    kind
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn classify_utf8_avx2(bytes: &[u8]) -> u8 {
    use std::arch::x86_64::*;
    let thresh = _mm256_set1_epi8(0xC4u8 as i8);
    let mut kind = 0u8;
    for block in bytes.chunks(4096) {
        let mut p = block.as_ptr();
        let mut rem = block.len();
        let mut m0 = _mm256_setzero_si256();
        let mut m1 = _mm256_setzero_si256();
        let mut m2 = _mm256_setzero_si256();
        let mut m3 = _mm256_setzero_si256();
        while rem >= 128 {
            m0 = _mm256_max_epu8(m0, _mm256_loadu_si256(p.cast()));
            m1 = _mm256_max_epu8(m1, _mm256_loadu_si256(p.add(32).cast()));
            m2 = _mm256_max_epu8(m2, _mm256_loadu_si256(p.add(64).cast()));
            m3 = _mm256_max_epu8(m3, _mm256_loadu_si256(p.add(96).cast()));
            p = p.add(128);
            rem -= 128;
        }
        while rem >= 32 {
            m0 = _mm256_max_epu8(m0, _mm256_loadu_si256(p.cast()));
            p = p.add(32);
            rem -= 32;
        }
        let m = _mm256_max_epu8(_mm256_max_epu8(m0, m1), _mm256_max_epu8(m2, m3));
        if _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_max_epu8(m, thresh), m)) != 0 {
            return 2;
        }
        if _mm256_movemask_epi8(m) != 0 {
            kind = 1;
        }
        for i in 0..rem {
            let b = *p.add(i);
            if b >= 0xC4 {
                return 2;
            }
            if b >= 0x80 {
                kind = 1;
            }
        }
    }
    kind
}

#[cfg(target_arch = "x86_64")]
unsafe fn classify_utf8_sse2(bytes: &[u8]) -> u8 {
    use std::arch::x86_64::*;
    let thresh = _mm_set1_epi8(0xC4u8 as i8);
    let mut kind = 0u8;
    for block in bytes.chunks(4096) {
        let mut p = block.as_ptr();
        let mut rem = block.len();
        let mut m0 = _mm_setzero_si128();
        let mut m1 = _mm_setzero_si128();
        let mut m2 = _mm_setzero_si128();
        let mut m3 = _mm_setzero_si128();
        while rem >= 64 {
            m0 = _mm_max_epu8(m0, _mm_loadu_si128(p.cast()));
            m1 = _mm_max_epu8(m1, _mm_loadu_si128(p.add(16).cast()));
            m2 = _mm_max_epu8(m2, _mm_loadu_si128(p.add(32).cast()));
            m3 = _mm_max_epu8(m3, _mm_loadu_si128(p.add(48).cast()));
            p = p.add(64);
            rem -= 64;
        }
        while rem >= 16 {
            m0 = _mm_max_epu8(m0, _mm_loadu_si128(p.cast()));
            p = p.add(16);
            rem -= 16;
        }
        let m = _mm_max_epu8(_mm_max_epu8(m0, m1), _mm_max_epu8(m2, m3));
        if _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_max_epu8(m, thresh), m)) != 0 {
            return 2;
        }
        if _mm_movemask_epi8(m) != 0 {
            kind = 1;
        }
        for i in 0..rem {
            let b = *p.add(i);
            if b >= 0xC4 {
                return 2;
            }
            if b >= 0x80 {
                kind = 1;
            }
        }
    }
    kind
}

/// Index of the first byte `>= 0x80` in `bytes`, or `bytes.len()` if pure ASCII.
#[inline]
pub(crate) fn first_non_ascii(bytes: &[u8]) -> usize {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the base aarch64 ABI.
        unsafe { first_non_ascii_neon(bytes) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was verified at runtime.
            return unsafe { first_non_ascii_avx2(bytes) };
        }
        // SAFETY: SSE2 is part of the base x86_64 ABI.
        unsafe { first_non_ascii_sse2(bytes) }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        first_non_ascii_scalar(bytes)
    }
}

#[cfg(any(test, not(target_arch = "x86_64")))]
pub(crate) fn first_non_ascii_scalar(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i + 8 <= bytes.len() {
        let word = u64::from_ne_bytes(bytes[i..i + 8].try_into().unwrap());
        if (word & 0x8080_8080_8080_8080) != 0 {
            break;
        }
        i += 8;
    }
    while i < bytes.len() && bytes[i] < 0x80 {
        i += 1;
    }
    i
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn first_non_ascii_vec_neon(v: std::arch::aarch64::uint8x16_t) -> usize {
    use std::arch::aarch64::*;
    let hi = vcgeq_u8(v, vdupq_n_u8(0x80));
    let nibbles = vshrn_n_u16(vreinterpretq_u16_u8(hi), 4);
    (vget_lane_u64(vreinterpret_u64_u8(nibbles), 0).trailing_zeros() >> 2) as usize
}

#[cfg(target_arch = "aarch64")]
unsafe fn first_non_ascii_neon(bytes: &[u8]) -> usize {
    use std::arch::aarch64::*;
    let len = bytes.len();
    let base = bytes.as_ptr();
    let mut i = 0;
    while i + 64 <= len {
        let v0 = vld1q_u8(base.add(i));
        let v1 = vld1q_u8(base.add(i + 16));
        let v2 = vld1q_u8(base.add(i + 32));
        let v3 = vld1q_u8(base.add(i + 48));
        let any = vorrq_u8(vorrq_u8(v0, v1), vorrq_u8(v2, v3));
        if vmaxvq_u8(any) >= 0x80 {
            if vmaxvq_u8(v0) >= 0x80 {
                return i + first_non_ascii_vec_neon(v0);
            }
            if vmaxvq_u8(v1) >= 0x80 {
                return i + 16 + first_non_ascii_vec_neon(v1);
            }
            if vmaxvq_u8(v2) >= 0x80 {
                return i + 32 + first_non_ascii_vec_neon(v2);
            }
            return i + 48 + first_non_ascii_vec_neon(v3);
        }
        i += 64;
    }
    while i + 16 <= len {
        let v = vld1q_u8(base.add(i));
        if vmaxvq_u8(v) >= 0x80 {
            return i + first_non_ascii_vec_neon(v);
        }
        i += 16;
    }
    i + first_non_ascii_scalar(&bytes[i..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn first_non_ascii_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let len = bytes.len();
    let base = bytes.as_ptr();
    let mut i = 0;
    while i + 32 <= len {
        let v = _mm256_loadu_si256(base.add(i).cast());
        let mask = _mm256_movemask_epi8(v);
        if mask != 0 {
            return i + mask.trailing_zeros() as usize;
        }
        i += 32;
    }
    i + first_non_ascii_sse2(&bytes[i..])
}

#[cfg(target_arch = "x86_64")]
unsafe fn first_non_ascii_sse2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let len = bytes.len();
    let base = bytes.as_ptr();
    let mut i = 0;
    while i + 16 <= len {
        let v = _mm_loadu_si128(base.add(i).cast());
        let mask = _mm_movemask_epi8(v);
        if mask != 0 {
            return i + mask.trailing_zeros() as usize;
        }
        i += 16;
    }
    while i < len && *base.add(i) < 0x80 {
        i += 1;
    }
    i
}

#[inline(always)]
pub(crate) fn needs_escape_word(word: u64) -> bool {
    let z = |w: u64| w.wrapping_sub(0x0101_0101_0101_0101) & !w;
    ((z(word & 0xe0e0_e0e0_e0e0_e0e0)
        | z(word ^ 0x2222_2222_2222_2222)
        | z(word ^ 0x5c5c_5c5c_5c5c_5c5c))
        & 0x8080_8080_8080_8080)
        != 0
}

#[inline(always)]
fn needs_json_escape_lt16(bytes: &[u8]) -> bool {
    let len = bytes.len();
    if len == 0 {
        return false;
    }
    if len < 4 {
        let b0 = bytes[0];
        let b1 = bytes[len >> 1];
        let b2 = bytes[len - 1];
        let bad = |b: u8| (b < 0x20) | (b == b'"') | (b == b'\\');
        return bad(b0) | bad(b1) | bad(b2);
    }
    if len < 8 {
        let lo = u32::from_ne_bytes(bytes[..4].try_into().unwrap());
        let hi = u32::from_ne_bytes(bytes[len - 4..].try_into().unwrap());
        return needs_escape_word(u64::from(lo) | (u64::from(hi) << 32));
    }
    let w0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    let w1 = u64::from_ne_bytes(bytes[len - 8..].try_into().unwrap());
    needs_escape_word(w0) | needs_escape_word(w1)
}

/// True iff `bytes` contains any byte requiring JSON string escaping
/// (`< 0x20`, `'"'`, or `'\\'`).
#[inline]
pub(crate) fn needs_json_escape(bytes: &[u8]) -> bool {
    if bytes.len() >= 16 {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: `bytes.len() >= 16` and NEON is baseline on aarch64.
            return unsafe { needs_json_escape_neon(bytes) };
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `bytes.len() >= 16` and SSE2 is baseline on x86_64.
            return unsafe { needs_json_escape_sse2(bytes) };
        }
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        needs_json_escape_lt16(bytes)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        needs_json_escape_scalar(bytes)
    }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
#[inline]
pub(crate) fn needs_json_escape_scalar(bytes: &[u8]) -> bool {
    if bytes.len() < 16 {
        return needs_json_escape_lt16(bytes);
    }
    let (words, tail) = bytes.as_chunks::<8>();
    words
        .iter()
        .any(|word| needs_escape_word(u64::from_ne_bytes(*word)))
        || tail.iter().any(|&b| b < 0x20 || b == b'"' || b == b'\\')
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn needs_json_escape_neon(bytes: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let ctrl = vdupq_n_u8(0x20);
    let quote = vdupq_n_u8(b'"');
    let slash = vdupq_n_u8(b'\\');
    let check = |v: uint8x16_t| -> uint8x16_t {
        vorrq_u8(
            vorrq_u8(vcltq_u8(v, ctrl), vceqq_u8(v, quote)),
            vceqq_u8(v, slash),
        )
    };
    let mut acc = check(vld1q_u8(ptr.add(len - 16)));
    let mut i = 0;
    while i + 16 < len {
        acc = vorrq_u8(acc, check(vld1q_u8(ptr.add(i))));
        i += 16;
    }
    vmaxvq_u8(acc) != 0
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn needs_json_escape_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let ctrl = _mm_set1_epi8(0x1F);
    let quote = _mm_set1_epi8(b'"' as i8);
    let slash = _mm_set1_epi8(b'\\' as i8);
    let check = |v: __m128i| -> __m128i {
        let is_ctrl = _mm_cmpeq_epi8(_mm_max_epu8(v, ctrl), ctrl);
        let is_q = _mm_cmpeq_epi8(v, quote);
        let is_s = _mm_cmpeq_epi8(v, slash);
        _mm_or_si128(_mm_or_si128(is_ctrl, is_q), is_s)
    };
    let mut acc = check(_mm_loadu_si128(ptr.add(len - 16).cast()));
    let mut i = 0;
    while i + 16 < len {
        acc = _mm_or_si128(acc, check(_mm_loadu_si128(ptr.add(i).cast())));
        i += 16;
    }
    _mm_movemask_epi8(acc) != 0
}

#[inline(always)]
fn is_clean_json_ascii_lt16(bytes: &[u8]) -> bool {
    let len = bytes.len();
    if len == 0 {
        return true;
    }
    if len < 4 {
        let b0 = bytes[0];
        let b1 = bytes[len >> 1];
        let b2 = bytes[len - 1];
        let bad = |b: u8| !(0x20..0x80).contains(&b) | (b == b'"') | (b == b'\\');
        return !(bad(b0) | bad(b1) | bad(b2));
    }
    if len < 8 {
        let lo = u32::from_ne_bytes(bytes[..4].try_into().unwrap());
        let hi = u32::from_ne_bytes(bytes[len - 4..].try_into().unwrap());
        let w = u64::from(lo) | (u64::from(hi) << 32);
        return (w & 0x8080_8080_8080_8080) == 0 && !needs_escape_word(w);
    }
    let w0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
    let w1 = u64::from_ne_bytes(bytes[len - 8..].try_into().unwrap());
    ((w0 | w1) & 0x8080_8080_8080_8080) == 0 && !(needs_escape_word(w0) | needs_escape_word(w1))
}

/// True iff every byte in `bytes` is in `0x20..0x80` and not `'"'` or `'\\'`.
#[inline]
pub(crate) fn is_clean_json_ascii(bytes: &[u8]) -> bool {
    if bytes.len() >= 16 {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: `bytes.len() >= 16` and NEON is baseline on aarch64.
            return unsafe { is_clean_json_ascii_neon(bytes) };
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `bytes.len() >= 16` and SSE2 is baseline on x86_64.
            return unsafe { is_clean_json_ascii_sse2(bytes) };
        }
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        is_clean_json_ascii_lt16(bytes)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        is_clean_json_ascii_scalar(bytes)
    }
}

#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64"))))]
#[inline]
pub(crate) fn is_clean_json_ascii_scalar(bytes: &[u8]) -> bool {
    if bytes.len() < 16 {
        return is_clean_json_ascii_lt16(bytes);
    }
    let (words, tail) = bytes.as_chunks::<8>();
    !words.iter().any(|w| {
        let word = u64::from_ne_bytes(*w);
        (word & 0x8080_8080_8080_8080) != 0 || needs_escape_word(word)
    }) && !tail
        .iter()
        .any(|&b| !(0x20..0x80).contains(&b) || b == b'"' || b == b'\\')
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn is_clean_json_ascii_neon(bytes: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let lo = vdupq_n_u8(0x20);
    let hi = vdupq_n_u8(0x80);
    let quote = vdupq_n_u8(b'"');
    let slash = vdupq_n_u8(b'\\');
    let bad = |v: uint8x16_t| -> uint8x16_t {
        vorrq_u8(
            vorrq_u8(vcltq_u8(v, lo), vcgeq_u8(v, hi)),
            vorrq_u8(vceqq_u8(v, quote), vceqq_u8(v, slash)),
        )
    };
    let mut acc = bad(vld1q_u8(ptr.add(len - 16)));
    let mut i = 0;
    while i + 16 < len {
        acc = vorrq_u8(acc, bad(vld1q_u8(ptr.add(i))));
        i += 16;
    }
    vmaxvq_u8(acc) == 0
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn is_clean_json_ascii_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let ctrl = _mm_set1_epi8(0x1F);
    let quote = _mm_set1_epi8(b'"' as i8);
    let slash = _mm_set1_epi8(b'\\' as i8);
    let bad = |v: __m128i| -> __m128i {
        let is_ctrl = _mm_cmpeq_epi8(_mm_max_epu8(v, ctrl), ctrl);
        let is_q = _mm_cmpeq_epi8(v, quote);
        let is_s = _mm_cmpeq_epi8(v, slash);
        // High bit of `v` already catches `>= 0x80` under `movemask`.
        _mm_or_si128(_mm_or_si128(v, is_ctrl), _mm_or_si128(is_q, is_s))
    };
    let mut acc = bad(_mm_loadu_si128(ptr.add(len - 16).cast()));
    let mut i = 0;
    while i + 16 < len {
        acc = _mm_or_si128(acc, bad(_mm_loadu_si128(ptr.add(i).cast())));
        i += 16;
    }
    _mm_movemask_epi8(acc) == 0
}

/// True iff `bytes` is non-empty and every byte is printable non-whitespace
/// ASCII (`0x21..=0x7E`) excluding `','`.
#[cfg(any(test, feature = "cli"))]
#[inline]
pub(crate) fn is_plain_cli_vin(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    if bytes.len() >= 16 {
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: `bytes.len() >= 16` and NEON is baseline on aarch64.
            return unsafe { is_plain_cli_vin_neon(bytes) };
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `bytes.len() >= 16` and SSE2 is baseline on x86_64.
            return unsafe { is_plain_cli_vin_sse2(bytes) };
        }
    }
    is_plain_cli_vin_scalar(bytes)
}

#[cfg(any(test, feature = "cli"))]
#[inline]
pub(crate) fn is_plain_cli_vin_scalar(bytes: &[u8]) -> bool {
    !bytes.is_empty() && !bytes.iter().any(|&b| b <= 0x20 || b >= 0x7F || b == b',')
}

#[cfg(all(target_arch = "aarch64", any(test, feature = "cli")))]
#[inline]
unsafe fn is_plain_cli_vin_neon(bytes: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let lo = vdupq_n_u8(0x20);
    let hi = vdupq_n_u8(0x7F);
    let comma = vdupq_n_u8(b',');
    let bad = |v: uint8x16_t| -> uint8x16_t {
        vorrq_u8(
            vorrq_u8(vcleq_u8(v, lo), vcgeq_u8(v, hi)),
            vceqq_u8(v, comma),
        )
    };
    let mut acc = bad(vld1q_u8(ptr.add(len - 16)));
    let mut i = 0;
    while i + 16 <= len {
        acc = vorrq_u8(acc, bad(vld1q_u8(ptr.add(i))));
        i += 16;
    }
    vmaxvq_u8(acc) == 0
}

#[cfg(all(target_arch = "x86_64", any(test, feature = "cli")))]
#[inline]
unsafe fn is_plain_cli_vin_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let len = bytes.len();
    let ptr = bytes.as_ptr();
    let bias = _mm_set1_epi8(0x80u8 as i8);
    let lo = _mm_set1_epi8((0x21u8 ^ 0x80) as i8);
    let hi = _mm_set1_epi8((0x7Eu8 ^ 0x80) as i8);
    let comma = _mm_set1_epi8(b',' as i8);
    let bad = |v: __m128i| -> __m128i {
        let vs = _mm_xor_si128(v, bias);
        _mm_or_si128(
            _mm_or_si128(_mm_cmpgt_epi8(lo, vs), _mm_cmpgt_epi8(vs, hi)),
            _mm_cmpeq_epi8(v, comma),
        )
    };
    let mut acc = bad(_mm_loadu_si128(ptr.add(len - 16).cast()));
    let mut i = 0;
    while i + 16 <= len {
        acc = _mm_or_si128(acc, bad(_mm_loadu_si128(ptr.add(i).cast())));
        i += 16;
    }
    _mm_movemask_epi8(acc) == 0
}

/// True iff all 17 bytes are ASCII and contain neither `'\n'` nor `'\r'`.
#[cfg(any(test, feature = "parquet"))]
#[inline]
pub(crate) fn is_clean_text_line_17(b: &[u8; 17]) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the base aarch64 ABI.
        unsafe { is_clean_text_line_17_neon(b) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of the base x86_64 ABI.
        unsafe { is_clean_text_line_17_sse2(b) }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        is_clean_text_line_17_scalar(b)
    }
}

#[cfg(any(
    test,
    all(
        feature = "parquet",
        not(any(target_arch = "aarch64", target_arch = "x86_64"))
    )
))]
#[inline]
pub(crate) fn is_clean_text_line_17_scalar(b: &[u8; 17]) -> bool {
    b.iter().all(|&c| c < 0x80 && c != b'\n' && c != b'\r')
}

#[cfg(all(target_arch = "aarch64", any(test, feature = "parquet")))]
#[inline]
unsafe fn is_clean_text_line_17_neon(b: &[u8; 17]) -> bool {
    use std::arch::aarch64::*;
    let v = vld1q_u8(b.as_ptr());
    let bad = vorrq_u8(
        vorrq_u8(
            vcgeq_u8(v, vdupq_n_u8(0x80)),
            vceqq_u8(v, vdupq_n_u8(b'\n')),
        ),
        vceqq_u8(v, vdupq_n_u8(b'\r')),
    );
    let last = b[16];
    vmaxvq_u8(bad) == 0 && last < 0x80 && last != b'\n' && last != b'\r'
}

#[cfg(all(target_arch = "x86_64", any(test, feature = "parquet")))]
#[inline]
unsafe fn is_clean_text_line_17_sse2(b: &[u8; 17]) -> bool {
    use std::arch::x86_64::*;
    let v = _mm_loadu_si128(b.as_ptr().cast());
    let bad = _mm_or_si128(
        v,
        _mm_or_si128(
            _mm_cmpeq_epi8(v, _mm_set1_epi8(b'\n' as i8)),
            _mm_cmpeq_epi8(v, _mm_set1_epi8(b'\r' as i8)),
        ),
    );
    let last = b[16];
    _mm_movemask_epi8(bad) == 0 && last < 0x80 && last != b'\n' && last != b'\r'
}

/// Bitmask with bit `i` set iff `b[i] == b'\n'`.
#[inline]
pub(crate) fn newline_mask_16(b: &[u8; 16]) -> u16 {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is part of the base aarch64 ABI.
        unsafe { newline_mask_16_neon(b) }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is part of the base x86_64 ABI.
        unsafe { newline_mask_16_sse2(b) }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        newline_mask_16_scalar(b)
    }
}

#[cfg(any(test, not(target_arch = "x86_64")))]
#[inline]
pub(crate) fn newline_mask_16_scalar(b: &[u8; 16]) -> u16 {
    let mut mask = 0u16;
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            mask |= 1 << i;
        }
    }
    mask
}

#[cfg(target_arch = "aarch64")]
#[inline]
unsafe fn newline_mask_16_neon(b: &[u8; 16]) -> u16 {
    use std::arch::aarch64::*;
    let eq = vceqq_u8(vld1q_u8(b.as_ptr()), vdupq_n_u8(b'\n'));
    if vmaxvq_u8(eq) == 0 {
        return 0;
    }
    newline_mask_16_scalar(b)
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn newline_mask_16_sse2(b: &[u8; 16]) -> u16 {
    use std::arch::x86_64::*;
    let v = _mm_loadu_si128(b.as_ptr().cast());
    _mm_movemask_epi8(_mm_cmpeq_epi8(v, _mm_set1_epi8(b'\n' as i8))) as u16
}

/// Write `start + step`, `start + 2*step`, ..., `start + count*step` (wrapping)
/// into `dst[..count]`.
///
/// # Safety
/// `dst` must be valid for writes of `count` `i32` elements.
#[cfg(any(test, feature = "arrow"))]
#[inline]
pub(crate) unsafe fn fill_linear_i32(dst: *mut i32, start: i32, step: i32, count: usize) {
    #[cfg(target_arch = "aarch64")]
    {
        fill_linear_i32_neon(dst, start, step, count);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if count >= 16 && std::arch::is_x86_feature_detected!("avx2") {
            fill_linear_i32_avx2(dst, start, step, count);
        } else {
            fill_linear_i32_sse2(dst, start, step, count);
        }
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        fill_linear_i32_scalar(dst, start, step, count);
    }
}

#[cfg(any(
    test,
    all(
        feature = "arrow",
        not(any(target_arch = "aarch64", target_arch = "x86_64"))
    )
))]
#[inline]
pub(crate) unsafe fn fill_linear_i32_scalar(dst: *mut i32, start: i32, step: i32, count: usize) {
    let mut end = start;
    for i in 0..count {
        end = end.wrapping_add(step);
        *dst.add(i) = end;
    }
}

#[cfg(all(target_arch = "aarch64", any(test, feature = "arrow")))]
#[inline]
unsafe fn fill_linear_i32_neon(dst: *mut i32, start: i32, step: i32, count: usize) {
    use std::arch::aarch64::*;
    let mut i = 0;
    if count >= 4 {
        let ramp: [i32; 4] = [
            start.wrapping_add(step),
            start.wrapping_add(step.wrapping_mul(2)),
            start.wrapping_add(step.wrapping_mul(3)),
            start.wrapping_add(step.wrapping_mul(4)),
        ];
        let mut v0 = vld1q_s32(ramp.as_ptr());
        let inc4 = vdupq_n_s32(step.wrapping_mul(4));
        if count >= 8 {
            let mut v1 = vaddq_s32(v0, inc4);
            let inc8 = vdupq_n_s32(step.wrapping_mul(8));
            while i + 8 <= count {
                vst1q_s32(dst.add(i), v0);
                vst1q_s32(dst.add(i + 4), v1);
                v0 = vaddq_s32(v0, inc8);
                v1 = vaddq_s32(v1, inc8);
                i += 8;
            }
        }
        if i + 4 <= count {
            vst1q_s32(dst.add(i), v0);
            i += 4;
        }
    }
    let mut end = start.wrapping_add((i as i32).wrapping_mul(step));
    match count - i {
        0 => {}
        1 => {
            *dst.add(i) = end.wrapping_add(step);
        }
        2 => {
            end = end.wrapping_add(step);
            *dst.add(i) = end;
            *dst.add(i + 1) = end.wrapping_add(step);
        }
        3 => {
            end = end.wrapping_add(step);
            *dst.add(i) = end;
            end = end.wrapping_add(step);
            *dst.add(i + 1) = end;
            *dst.add(i + 2) = end.wrapping_add(step);
        }
        _ => std::hint::unreachable_unchecked(),
    }
}

#[cfg(all(target_arch = "x86_64", any(test, feature = "arrow")))]
#[target_feature(enable = "avx2")]
unsafe fn fill_linear_i32_avx2(dst: *mut i32, start: i32, step: i32, count: usize) {
    use std::arch::x86_64::*;
    let mut v0 = _mm256_setr_epi32(
        start.wrapping_add(step),
        start.wrapping_add(step.wrapping_mul(2)),
        start.wrapping_add(step.wrapping_mul(3)),
        start.wrapping_add(step.wrapping_mul(4)),
        start.wrapping_add(step.wrapping_mul(5)),
        start.wrapping_add(step.wrapping_mul(6)),
        start.wrapping_add(step.wrapping_mul(7)),
        start.wrapping_add(step.wrapping_mul(8)),
    );
    let inc8 = _mm256_set1_epi32(step.wrapping_mul(8));
    let mut v1 = _mm256_add_epi32(v0, inc8);
    let inc16 = _mm256_set1_epi32(step.wrapping_mul(16));
    let mut i = 0;
    while i + 16 <= count {
        _mm256_storeu_si256(dst.add(i).cast(), v0);
        _mm256_storeu_si256(dst.add(i + 8).cast(), v1);
        v0 = _mm256_add_epi32(v0, inc16);
        v1 = _mm256_add_epi32(v1, inc16);
        i += 16;
    }
    if i + 8 <= count {
        _mm256_storeu_si256(dst.add(i).cast(), v0);
        i += 8;
    }
    fill_linear_i32_sse2(
        dst.add(i),
        start.wrapping_add((i as i32).wrapping_mul(step)),
        step,
        count - i,
    );
}

#[cfg(all(target_arch = "x86_64", any(test, feature = "arrow")))]
#[inline]
unsafe fn fill_linear_i32_sse2(dst: *mut i32, start: i32, step: i32, count: usize) {
    use std::arch::x86_64::*;
    let mut i = 0;
    if count >= 4 {
        let mut v0 = _mm_setr_epi32(
            start.wrapping_add(step),
            start.wrapping_add(step.wrapping_mul(2)),
            start.wrapping_add(step.wrapping_mul(3)),
            start.wrapping_add(step.wrapping_mul(4)),
        );
        let inc4 = _mm_set1_epi32(step.wrapping_mul(4));
        if count >= 8 {
            let mut v1 = _mm_add_epi32(v0, inc4);
            let inc8 = _mm_set1_epi32(step.wrapping_mul(8));
            while i + 8 <= count {
                _mm_storeu_si128(dst.add(i).cast(), v0);
                _mm_storeu_si128(dst.add(i + 4).cast(), v1);
                v0 = _mm_add_epi32(v0, inc8);
                v1 = _mm_add_epi32(v1, inc8);
                i += 8;
            }
        }
        if i + 4 <= count {
            _mm_storeu_si128(dst.add(i).cast(), v0);
            i += 4;
        }
    }
    let mut end = start.wrapping_add((i as i32).wrapping_mul(step));
    match count - i {
        0 => {}
        1 => {
            *dst.add(i) = end.wrapping_add(step);
        }
        2 => {
            end = end.wrapping_add(step);
            *dst.add(i) = end;
            *dst.add(i + 1) = end.wrapping_add(step);
        }
        3 => {
            end = end.wrapping_add(step);
            *dst.add(i) = end;
            end = end.wrapping_add(step);
            *dst.add(i + 1) = end;
            *dst.add(i + 2) = end.wrapping_add(step);
        }
        _ => std::hint::unreachable_unchecked(),
    }
}

/// Copy `len` non-overlapping bytes from `src` to `dst`, inlining short copies
/// (common for VIN strings and lookup values) to avoid external `memcpy` calls.
///
/// # Safety
/// `src` must be readable for `len` bytes, `dst` must be writable for `len`
/// bytes, and the regions must not overlap.
#[inline(always)]
pub(crate) unsafe fn copy_short_nonoverlapping(src: *const u8, dst: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    if len <= 16 {
        if len >= 8 {
            let a = std::ptr::read_unaligned(src.cast::<u64>());
            let b = std::ptr::read_unaligned(src.add(len - 8).cast::<u64>());
            std::ptr::write_unaligned(dst.cast::<u64>(), a);
            std::ptr::write_unaligned(dst.add(len - 8).cast::<u64>(), b);
        } else if len >= 4 {
            let a = std::ptr::read_unaligned(src.cast::<u32>());
            let b = std::ptr::read_unaligned(src.add(len - 4).cast::<u32>());
            std::ptr::write_unaligned(dst.cast::<u32>(), a);
            std::ptr::write_unaligned(dst.add(len - 4).cast::<u32>(), b);
        } else if len >= 2 {
            let a = std::ptr::read_unaligned(src.cast::<u16>());
            let b = std::ptr::read_unaligned(src.add(len - 2).cast::<u16>());
            std::ptr::write_unaligned(dst.cast::<u16>(), a);
            std::ptr::write_unaligned(dst.add(len - 2).cast::<u16>(), b);
        } else {
            *dst = *src;
        }
    } else if len <= 32 {
        let a = std::ptr::read_unaligned(src.cast::<u128>());
        let b = std::ptr::read_unaligned(src.add(len - 16).cast::<u128>());
        std::ptr::write_unaligned(dst.cast::<u128>(), a);
        std::ptr::write_unaligned(dst.add(len - 16).cast::<u128>(), b);
    } else {
        std::ptr::copy_nonoverlapping(src, dst, len);
    }
}

/// Write `count` copies of `src[..vlen]` to `dst`.
///
/// # Safety
/// `vlen > 0`, `count > 0`, `src` must be readable for `vlen` bytes, `dst`
/// must be writable for `vlen * count` bytes, and the regions must not overlap.
#[cfg(any(test, feature = "arrow"))]
#[inline(never)]
pub(crate) unsafe fn fill_repeated_bytes_raw(
    dst: *mut u8,
    src: *const u8,
    vlen: usize,
    count: usize,
) {
    if vlen == 1 {
        std::ptr::write_bytes(dst, *src, count);
        return;
    }
    let full = vlen * count;
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    if vlen <= 16 {
        if full < 16 {
            copy_short_nonoverlapping(src, dst, vlen);
            let mut copied = vlen;
            while copied < full {
                let chunk = copied.min(full - copied);
                copy_short_nonoverlapping(dst, dst.add(copied), chunk);
                copied += chunk;
            }
            return;
        }
        const TILE_LEN: [u8; 17] = [
            0, 16, 16, 15, 16, 15, 12, 14, 16, 9, 10, 11, 12, 13, 14, 15, 16,
        ];
        let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 32];
        let buf_ptr = buf.as_mut_ptr().cast::<u8>();
        let mut written = 0;
        while written < 16 {
            copy_short_nonoverlapping(src, buf_ptr.add(written), vlen);
            written += vlen;
        }
        let tile_len = *TILE_LEN.get_unchecked(vlen) as usize;
        let mut pos = 0;
        let step4 = tile_len * 4;
        #[cfg(target_arch = "aarch64")]
        {
            use std::arch::aarch64::*;
            let tile = vld1q_u8(buf_ptr);
            while pos + tile_len * 3 + 16 <= full {
                vst1q_u8(dst.add(pos), tile);
                vst1q_u8(dst.add(pos + tile_len), tile);
                vst1q_u8(dst.add(pos + tile_len * 2), tile);
                vst1q_u8(dst.add(pos + tile_len * 3), tile);
                pos += step4;
            }
            while pos + 16 <= full {
                vst1q_u8(dst.add(pos), tile);
                pos += tile_len;
            }
        }
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::*;
            let tile = _mm_loadu_si128(buf_ptr.cast());
            while pos + tile_len * 3 + 16 <= full {
                _mm_storeu_si128(dst.add(pos).cast(), tile);
                _mm_storeu_si128(dst.add(pos + tile_len).cast(), tile);
                _mm_storeu_si128(dst.add(pos + tile_len * 2).cast(), tile);
                _mm_storeu_si128(dst.add(pos + tile_len * 3).cast(), tile);
                pos += step4;
            }
            while pos + 16 <= full {
                _mm_storeu_si128(dst.add(pos).cast(), tile);
                pos += tile_len;
            }
        }
        let tail = full - pos;
        if tail != 0 {
            copy_short_nonoverlapping(buf_ptr, dst.add(pos), tail);
        }
        return;
    }
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    if vlen <= 64 {
        let mut p = dst;
        let tail_off = vlen - 16;
        #[cfg(target_arch = "aarch64")]
        {
            use std::arch::aarch64::*;
            if vlen <= 32 {
                let v0 = vld1q_u8(src);
                let v1 = vld1q_u8(src.add(tail_off));
                for _ in 0..count {
                    vst1q_u8(p, v0);
                    vst1q_u8(p.add(tail_off), v1);
                    p = p.add(vlen);
                }
            } else if vlen <= 48 {
                let v0 = vld1q_u8(src);
                let v1 = vld1q_u8(src.add(16));
                let v2 = vld1q_u8(src.add(tail_off));
                for _ in 0..count {
                    vst1q_u8(p, v0);
                    vst1q_u8(p.add(16), v1);
                    vst1q_u8(p.add(tail_off), v2);
                    p = p.add(vlen);
                }
            } else {
                let v0 = vld1q_u8(src);
                let v1 = vld1q_u8(src.add(16));
                let v2 = vld1q_u8(src.add(32));
                let v3 = vld1q_u8(src.add(tail_off));
                for _ in 0..count {
                    vst1q_u8(p, v0);
                    vst1q_u8(p.add(16), v1);
                    vst1q_u8(p.add(32), v2);
                    vst1q_u8(p.add(tail_off), v3);
                    p = p.add(vlen);
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::x86_64::*;
            if vlen <= 32 {
                let v0 = _mm_loadu_si128(src.cast());
                let v1 = _mm_loadu_si128(src.add(tail_off).cast());
                for _ in 0..count {
                    _mm_storeu_si128(p.cast(), v0);
                    _mm_storeu_si128(p.add(tail_off).cast(), v1);
                    p = p.add(vlen);
                }
            } else if vlen <= 48 {
                let v0 = _mm_loadu_si128(src.cast());
                let v1 = _mm_loadu_si128(src.add(16).cast());
                let v2 = _mm_loadu_si128(src.add(tail_off).cast());
                for _ in 0..count {
                    _mm_storeu_si128(p.cast(), v0);
                    _mm_storeu_si128(p.add(16).cast(), v1);
                    _mm_storeu_si128(p.add(tail_off).cast(), v2);
                    p = p.add(vlen);
                }
            } else {
                let v0 = _mm_loadu_si128(src.cast());
                let v1 = _mm_loadu_si128(src.add(16).cast());
                let v2 = _mm_loadu_si128(src.add(32).cast());
                let v3 = _mm_loadu_si128(src.add(tail_off).cast());
                for _ in 0..count {
                    _mm_storeu_si128(p.cast(), v0);
                    _mm_storeu_si128(p.add(16).cast(), v1);
                    _mm_storeu_si128(p.add(32).cast(), v2);
                    _mm_storeu_si128(p.add(tail_off).cast(), v3);
                    p = p.add(vlen);
                }
            }
        }
        return;
    }
    fill_repeated_bytes_scalar(dst, src, vlen, count);
}

#[cfg(any(test, feature = "arrow"))]
#[inline]
pub(crate) unsafe fn fill_repeated_bytes_scalar(
    dst: *mut u8,
    src: *const u8,
    vlen: usize,
    count: usize,
) {
    let full = vlen * count;
    if vlen == 1 {
        std::ptr::write_bytes(dst, *src, count);
        return;
    }
    copy_short_nonoverlapping(src, dst, vlen);
    let mut copied = vlen;
    while copied < full {
        let chunk = copied.min(full - copied);
        if chunk <= 32 {
            copy_short_nonoverlapping(dst, dst.add(copied), chunk);
        } else {
            std::ptr::copy_nonoverlapping(dst, dst.add(copied), chunk);
        }
        copied += chunk;
    }
}

/// Compare `s` against a 3-byte literal without emitting a `memcmp` PLT call.
#[inline(always)]
pub(crate) fn eq_bytes_3(s: &str, lit: &[u8; 3]) -> bool {
    let b = s.as_bytes();
    b.len() == 3 && b[0] == lit[0] && b[1] == lit[1] && b[2] == lit[2]
}

/// Compare `s` against a 7-byte literal using two overlapping unaligned `u32` loads.
#[inline(always)]
pub(crate) fn eq_bytes_7(s: &str, lit: &[u8; 7]) -> bool {
    let b = s.as_bytes();
    b.len() == 7
        && u32::from_ne_bytes([b[0], b[1], b[2], b[3]])
            == u32::from_ne_bytes([lit[0], lit[1], lit[2], lit[3]])
        && u32::from_ne_bytes([b[3], b[4], b[5], b[6]])
            == u32::from_ne_bytes([lit[3], lit[4], lit[5], lit[6]])
}

/// Compare `s` against a fixed `9..=16`-byte literal using two overlapping
/// unaligned `u64` loads, avoiding an external `memcmp` call on AArch64.
#[inline(always)]
pub(crate) fn eq_bytes_9_to_16<const N: usize>(s: &str, lit: &[u8; N]) -> bool {
    const { assert!(N >= 9 && N <= 16) };
    let b = s.as_bytes();
    if b.len() != N {
        return false;
    }
    // SAFETY: `b.len() == N` and `9 <= N <= 16`, so `0..8` and `N-8..N` are in bounds.
    unsafe {
        let p = b.as_ptr();
        let q = lit.as_ptr();
        std::ptr::read_unaligned(p.cast::<u64>()) == std::ptr::read_unaligned(q.cast::<u64>())
            && std::ptr::read_unaligned(p.add(N - 8).cast::<u64>())
                == std::ptr::read_unaligned(q.add(N - 8).cast::<u64>())
    }
}

/// Compare `s` against a 14-byte literal without emitting a `memcmp` PLT call.
#[inline(always)]
pub(crate) fn eq_bytes_14(s: &str, lit: &[u8; 14]) -> bool {
    eq_bytes_9_to_16(s, lit)
}

/// Compare `s` against an 18-byte literal using three unaligned `u64` loads.
#[inline(always)]
pub(crate) fn eq_bytes_18(s: &str, lit: &[u8; 18]) -> bool {
    let b = s.as_bytes();
    if b.len() != 18 {
        return false;
    }
    // SAFETY: `b.len() == 18`, so offsets `0`, `8`, and `10` each have 8 readable bytes.
    unsafe {
        let p = b.as_ptr();
        let q = lit.as_ptr();
        std::ptr::read_unaligned(p.cast::<u64>()) == std::ptr::read_unaligned(q.cast::<u64>())
            && std::ptr::read_unaligned(p.add(8).cast::<u64>())
                == std::ptr::read_unaligned(q.add(8).cast::<u64>())
            && std::ptr::read_unaligned(p.add(10).cast::<u64>())
                == std::ptr::read_unaligned(q.add(10).cast::<u64>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vin_weighted_sum_matches_scalar_across_all_ascii_mutations() {
        let mut base = *b"1HGCM82633A004352";
        for pos in 0..17 {
            for byte in 0u8..=255u8 {
                let mut b = base;
                b[pos] = byte;
                assert_eq!(
                    vin_weighted_sum_17(&b),
                    vin_weighted_sum_17_scalar(&b),
                    "pos={pos} byte={byte}"
                );
            }
        }
        base[2] = b'9';
        for pos in 0..17 {
            for byte in 0u8..=255u8 {
                let mut b = base;
                b[pos] = byte;
                assert_eq!(
                    vin_weighted_sum_17(&b),
                    vin_weighted_sum_17_scalar(&b),
                    "lowvol pos={pos} byte={byte}"
                );
            }
        }
    }

    #[test]
    fn clean_vin_ascii_and_text_line_match_scalar() {
        let mut base = *b"1HGCM82633A004352";
        for pos in 0..17 {
            for byte in 0u8..=255u8 {
                base[pos] = byte;
                assert_eq!(
                    is_clean_vin_ascii_17(&base),
                    is_clean_vin_ascii_17_scalar(&base),
                    "vin pos={pos} byte={byte}"
                );
                assert_eq!(
                    is_clean_text_line_17(&base),
                    is_clean_text_line_17_scalar(&base),
                    "line pos={pos} byte={byte}"
                );
                base[pos] = b'1';
            }
        }
    }

    #[test]
    fn byte_predicates_match_scalar_across_lengths_and_positions() {
        let probes = [
            0x00u8, 0x09, 0x0A, 0x0D, 0x1F, 0x20, 0x21, b'"', b',', b'\\', 0x7E, 0x7F, 0x80, 0xC3,
            0xC4, 0xFF,
        ];
        for len in 0..=16 {
            let clean = vec![b'A'; len];
            assert!(!needs_json_escape_scalar(&clean), "clean len={len}");
            for pos in 0..len {
                for &byte in &probes {
                    let mut buf = vec![b'A'; len];
                    buf[pos] = byte;
                    let want = buf.iter().any(|&b| b < 0x20 || b == b'"' || b == b'\\');
                    assert_eq!(
                        needs_json_escape_scalar(&buf),
                        want,
                        "len={len} pos={pos} byte={byte:#x}"
                    );
                    assert_eq!(
                        needs_json_escape(&buf),
                        want,
                        "dispatch len={len} pos={pos} byte={byte:#x}"
                    );
                }
            }
        }
        for len in [0, 1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 130] {
            let clean = vec![b'A'; len];
            assert_eq!(needs_json_escape(&clean), needs_json_escape_scalar(&clean));
            assert_eq!(
                is_clean_json_ascii(&clean),
                is_clean_json_ascii_scalar(&clean)
            );
            assert_eq!(is_plain_cli_vin(&clean), is_plain_cli_vin_scalar(&clean));
            assert_eq!(first_non_ascii(&clean), first_non_ascii_scalar(&clean));
            assert_eq!(classify_utf8(&clean), classify_utf8_scalar(&clean));
            for &byte in &probes {
                for pos in [0, len / 2, len.saturating_sub(1)] {
                    if len == 0 {
                        continue;
                    }
                    let mut buf = vec![b'A'; len];
                    buf[pos] = byte;
                    assert_eq!(needs_json_escape(&buf), needs_json_escape_scalar(&buf));
                    assert_eq!(is_clean_json_ascii(&buf), is_clean_json_ascii_scalar(&buf));
                    assert_eq!(is_plain_cli_vin(&buf), is_plain_cli_vin_scalar(&buf));
                    assert_eq!(first_non_ascii(&buf), first_non_ascii_scalar(&buf));
                    assert_eq!(classify_utf8(&buf), classify_utf8_scalar(&buf));
                }
            }
        }
        // Check 4 KiB block boundary for classify_utf8.
        let mut big = vec![b'x'; 8200];
        big[4095] = 0xC3;
        assert_eq!(classify_utf8(&big), 1);
        big[4096] = 0xC4;
        assert_eq!(classify_utf8(&big), 2);
        big[8199] = 0xC4;
        big[4096] = b'x';
        assert_eq!(classify_utf8(&big), 2);
    }

    #[test]
    fn newline_mask_16_matches_scalar() {
        let clean = [b'A'; 16];
        assert_eq!(newline_mask_16(&clean), 0);
        assert_eq!(newline_mask_16(&clean), newline_mask_16_scalar(&clean));
        for pos in 0..16 {
            let mut b = [b'A'; 16];
            b[pos] = b'\n';
            assert_eq!(newline_mask_16(&b), 1u16 << pos);
            assert_eq!(newline_mask_16(&b), newline_mask_16_scalar(&b));
        }
        let mut multi = [b'A'; 16];
        for pos in [0, 3, 7, 8, 12, 15] {
            multi[pos] = b'\n';
        }
        assert_eq!(newline_mask_16(&multi), newline_mask_16_scalar(&multi));
        let all = [b'\n'; 16];
        assert_eq!(newline_mask_16(&all), u16::MAX);
    }

    #[test]
    fn fill_linear_i32_matches_scalar_including_wrapping() {
        for count in [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 33, 64] {
            for (start, step) in [(0, 0), (0, 17), (100, 1), (i32::MAX - 5, 3)] {
                let mut actual = vec![-123i32; count + 2];
                let mut expected = vec![-123i32; count + 2];
                unsafe {
                    fill_linear_i32(actual.as_mut_ptr().add(1), start, step, count);
                    fill_linear_i32_scalar(expected.as_mut_ptr().add(1), start, step, count);
                }
                assert_eq!(actual, expected, "count={count} start={start} step={step}");
            }
        }
    }

    #[test]
    fn copy_short_nonoverlapping_preserves_bytes_and_canaries() {
        let src: Vec<u8> = (0u8..64u8).map(|i| b'0'.wrapping_add(i)).collect();
        for len in 0..=64 {
            let mut dst = vec![0xCCu8; len + 16];
            unsafe {
                copy_short_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().add(8), len);
            }
            assert!(dst[..8].iter().all(|&b| b == 0xCC), "len={len} head");
            assert_eq!(&dst[8..8 + len], &src[..len], "len={len} body");
            assert!(dst[8 + len..].iter().all(|&b| b == 0xCC), "len={len} tail");
        }
    }

    #[test]
    fn fill_repeated_bytes_matches_scalar_with_guard_bytes() {
        let src: Vec<u8> = (0u8..80u8).map(|i| b'A' + (i % 26)).collect();
        for vlen in 1..=80 {
            for count in [1, 2, 3, 17, 64, 100] {
                let full = vlen * count;
                let mut actual = vec![0xAAu8; full + 32];
                let mut expected = vec![0xAAu8; full + 32];
                unsafe {
                    fill_repeated_bytes_raw(actual.as_mut_ptr().add(16), src.as_ptr(), vlen, count);
                    fill_repeated_bytes_scalar(
                        expected.as_mut_ptr().add(16),
                        src.as_ptr(),
                        vlen,
                        count,
                    );
                }
                assert_eq!(actual, expected, "vlen={vlen} count={count}");
            }
        }
    }
}
