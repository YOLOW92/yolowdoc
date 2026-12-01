//! 硬件自适应 UTF-8 校验与 UTF-16 LE/BE → UTF-8 解码。
//!
//! - UTF-8 校验：Keiser & Lemire (SPE 2021, *Validating UTF-8 in Less Than One Instruction
//!   Per Byte*)，结合全 ASCII 快速旁路（AVX2 32 B/iter、SSSE3/SSE2/NEON 16 B/iter）。
//! - UTF-16 解码：AVX2（16 码元/轮）/ SSE2 & NEON（8 码元/轮）ASCII 快路径打包，
//!   遇到非 ASCII 或代理对时无缝回退至标准精确解码。

use std::borrow::Cow;

/// 快速检测字节切片是否全为 ASCII（`< 0x80`）。
#[inline]
pub(crate) fn is_ascii_fast(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if bytes.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { is_ascii_avx2(bytes) };
        }
        if bytes.len() >= 16 && (f & super::FEAT_SSE2) != 0 {
            // SAFETY: 已探测 SSE2。
            return unsafe { is_ascii_sse2(bytes) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { is_ascii_neon(bytes) };
        }
    }
    is_ascii_scalar(bytes)
}

#[inline]
fn is_ascii_scalar(bytes: &[u8]) -> bool {
    const HI_MASK: u64 = 0x8080_8080_8080_8080;
    let (chunks, tail) = bytes.as_chunks::<8>();
    for c in chunks {
        if (u64::from_ne_bytes(*c) & HI_MASK) != 0 {
            return false;
        }
    }
    tail.iter().all(|&b| b < 0x80)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_ascii_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let mut ptr = bytes.as_ptr();
    let mut len = bytes.len();
    while len >= 64 {
        // SAFETY: `len >= 64`，两次 32 B 未对齐加载均在切片内。
        let v0 = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        let v1 = unsafe { _mm256_loadu_si256(ptr.add(32) as *const __m256i) };
        if _mm256_movemask_epi8(_mm256_or_si256(v0, v1)) != 0 {
            return false;
        }
        ptr = unsafe { ptr.add(64) };
        len -= 64;
    }
    while len >= 32 {
        // SAFETY: `len >= 32`。
        let v = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }
    // SAFETY: 剩余尾部在切片边界内。
    is_ascii_scalar(unsafe { std::slice::from_raw_parts(ptr, len) })
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn is_ascii_sse2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let mut ptr = bytes.as_ptr();
    let mut len = bytes.len();
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        if _mm_movemask_epi8(v) != 0 {
            return false;
        }
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    // SAFETY: 剩余尾部有效。
    is_ascii_scalar(unsafe { std::slice::from_raw_parts(ptr, len) })
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn is_ascii_neon(bytes: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let mut ptr = bytes.as_ptr();
    let mut len = bytes.len();
    while len >= 32 {
        // SAFETY: `len >= 32`。
        let v0 = unsafe { vld1q_u8(ptr) };
        let v1 = unsafe { vld1q_u8(ptr.add(16)) };
        if vmaxvq_u8(vorrq_u8(v0, v1)) >= 0x80 {
            return false;
        }
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { vld1q_u8(ptr) };
        if vmaxvq_u8(v) >= 0x80 {
            return false;
        }
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    // SAFETY: 剩余尾部有效。
    is_ascii_scalar(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// 硬件加速 UTF-8 合法性验证；合法时零拷贝返回 `&str`。
#[inline]
pub(crate) fn from_utf8(bytes: &[u8]) -> Result<&str, std::str::Utf8Error> {
    if is_valid_utf8(bytes) {
        // SAFETY: `is_valid_utf8` 已按 RFC 3629 严格验证全部字节均为合法 UTF-8。
        Ok(unsafe { std::str::from_utf8_unchecked(bytes) })
    } else {
        std::str::from_utf8(bytes)
    }
}

/// 硬件加速 `Vec<u8> -> String`（合法 UTF-8 零拷贝转移所有权，非法字节按 U+FFFD 替换）。
#[inline]
pub(crate) fn decode_utf8_owned(bytes: Vec<u8>) -> String {
    if is_valid_utf8(&bytes) {
        // SAFETY: `is_valid_utf8` 已严格证明 `bytes` 为合法 UTF-8。
        unsafe { String::from_utf8_unchecked(bytes) }
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// 硬件加速 `from_utf8_lossy`（合法 UTF-8 零拷贝借用）。
#[inline]
pub(crate) fn from_utf8_lossy(bytes: &[u8]) -> Cow<'_, str> {
    if is_valid_utf8(bytes) {
        // SAFETY: `is_valid_utf8` 已严格证明 `bytes` 为合法 UTF-8。
        Cow::Borrowed(unsafe { std::str::from_utf8_unchecked(bytes) })
    } else {
        String::from_utf8_lossy(bytes)
    }
}

/// 严格判断切片是否为合法 RFC 3629 UTF-8。
#[inline]
pub(crate) fn is_valid_utf8(bytes: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if bytes.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { validate_utf8_avx2(bytes) };
        }
        if bytes.len() >= 16 && (f & super::FEAT_SSSE3) != 0 {
            // SAFETY: 已探测 SSSE3。
            return unsafe { validate_utf8_ssse3(bytes) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if bytes.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { validate_utf8_neon(bytes) };
        }
    }
    is_valid_utf8_scalar(bytes)
}

#[inline]
fn is_valid_utf8_scalar(bytes: &[u8]) -> bool {
    if is_ascii_scalar(bytes) {
        return true;
    }
    std::str::from_utf8(bytes).is_ok()
}

// Keiser & Lemire (2021) 三表查找常量
const TOO_SHORT: u8 = 1 << 0;
const TOO_LONG: u8 = 1 << 1;
const OVERLONG_3: u8 = 1 << 2;
const TOO_LARGE: u8 = 1 << 3;
const SURROGATE: u8 = 1 << 4;
const OVERLONG_2: u8 = 1 << 5;
const OVERLONG_4: u8 = 1 << 6;
const TOO_LARGE_1000: u8 = 1 << 6;
const TWO_CONTS: u8 = 1 << 7;
const CARRY: u8 = TOO_SHORT | TOO_LONG | TWO_CONTS;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const B1_HI: [u8; 16] = [
    TOO_LONG,
    TOO_LONG,
    TOO_LONG,
    TOO_LONG,
    TOO_LONG,
    TOO_LONG,
    TOO_LONG,
    TOO_LONG,
    TWO_CONTS,
    TWO_CONTS,
    TWO_CONTS,
    TWO_CONTS,
    TOO_SHORT | OVERLONG_2,
    TOO_SHORT,
    TOO_SHORT | OVERLONG_3 | SURROGATE,
    TOO_SHORT | TOO_LARGE | TOO_LARGE_1000 | OVERLONG_4,
];

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const B1_LO: [u8; 16] = [
    CARRY | OVERLONG_3 | OVERLONG_2 | OVERLONG_4,
    CARRY | OVERLONG_2,
    CARRY,
    CARRY,
    CARRY | TOO_LARGE,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000 | SURROGATE,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
    CARRY | TOO_LARGE | TOO_LARGE_1000,
];

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
const B2_HI: [u8; 16] = [
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_LONG | OVERLONG_2 | TWO_CONTS | OVERLONG_3 | TOO_LARGE_1000 | OVERLONG_4,
    TOO_LONG | OVERLONG_2 | TWO_CONTS | OVERLONG_3 | TOO_LARGE,
    TOO_LONG | OVERLONG_2 | TWO_CONTS | SURROGATE | TOO_LARGE,
    TOO_LONG | OVERLONG_2 | TWO_CONTS | SURROGATE | TOO_LARGE,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
    TOO_SHORT,
];

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn validate_utf8_avx2(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;

    let zero = _mm256_setzero_si256();
    let mask_0f = _mm256_set1_epi8(0x0F);
    let mask_80 = _mm256_set1_epi8(0x80u8 as i8);
    let b1_hi =
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(B1_HI.as_ptr() as *const __m128i) });
    let b1_lo =
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(B1_LO.as_ptr() as *const __m128i) });
    let b2_hi =
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(B2_HI.as_ptr() as *const __m128i) });
    let thresh_2 = _mm256_set1_epi8(0xDFu8 as i8);
    let thresh_3 = _mm256_set1_epi8(0xEFu8 as i8);
    let incomplete_max = _mm256_setr_epi8(
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        0xEFu8 as i8,
        0xDFu8 as i8,
        0xBFu8 as i8,
    );

    let mut error = zero;
    let mut prev_input = zero;
    let mut prev_incomplete = zero;

    let mut ptr = bytes.as_ptr();
    let mut len = bytes.len();

    while len >= 32 {
        // SAFETY: `len >= 32`。
        let input = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        if _mm256_movemask_epi8(input) == 0 {
            error = _mm256_or_si256(error, prev_incomplete);
        } else {
            let prev_hi = _mm256_permute2x128_si256(prev_input, input, 0x21);
            let prev1 = _mm256_alignr_epi8(input, prev_hi, 15);
            let prev2 = _mm256_alignr_epi8(input, prev_hi, 14);
            let prev3 = _mm256_alignr_epi8(input, prev_hi, 13);

            let p1_hi = _mm256_and_si256(_mm256_srli_epi16(prev1, 4), mask_0f);
            let p1_lo = _mm256_and_si256(prev1, mask_0f);
            let cur_hi = _mm256_and_si256(_mm256_srli_epi16(input, 4), mask_0f);

            let sc = _mm256_and_si256(
                _mm256_and_si256(
                    _mm256_shuffle_epi8(b1_hi, p1_hi),
                    _mm256_shuffle_epi8(b1_lo, p1_lo),
                ),
                _mm256_shuffle_epi8(b2_hi, cur_hi),
            );
            let is_3_4 = _mm256_or_si256(
                _mm256_subs_epu8(prev2, thresh_2),
                _mm256_subs_epu8(prev3, thresh_3),
            );
            let must23 = _mm256_and_si256(_mm256_cmpgt_epi8(is_3_4, zero), mask_80);
            error = _mm256_or_si256(error, _mm256_xor_si256(sc, must23));
            prev_incomplete = _mm256_subs_epu8(input, incomplete_max);
        }
        prev_input = input;
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }

    if len > 0 {
        let mut tail = [0u8; 32];
        // SAFETY: `len < 32`，`[ptr .. ptr + len)` 为有效尾部。
        unsafe { std::ptr::copy_nonoverlapping(ptr, tail.as_mut_ptr(), len) };
        let input = unsafe { _mm256_loadu_si256(tail.as_ptr() as *const __m256i) };
        if _mm256_movemask_epi8(input) == 0 {
            error = _mm256_or_si256(error, prev_incomplete);
        } else {
            let prev_hi = _mm256_permute2x128_si256(prev_input, input, 0x21);
            let prev1 = _mm256_alignr_epi8(input, prev_hi, 15);
            let prev2 = _mm256_alignr_epi8(input, prev_hi, 14);
            let prev3 = _mm256_alignr_epi8(input, prev_hi, 13);

            let p1_hi = _mm256_and_si256(_mm256_srli_epi16(prev1, 4), mask_0f);
            let p1_lo = _mm256_and_si256(prev1, mask_0f);
            let cur_hi = _mm256_and_si256(_mm256_srli_epi16(input, 4), mask_0f);

            let sc = _mm256_and_si256(
                _mm256_and_si256(
                    _mm256_shuffle_epi8(b1_hi, p1_hi),
                    _mm256_shuffle_epi8(b1_lo, p1_lo),
                ),
                _mm256_shuffle_epi8(b2_hi, cur_hi),
            );
            let is_3_4 = _mm256_or_si256(
                _mm256_subs_epu8(prev2, thresh_2),
                _mm256_subs_epu8(prev3, thresh_3),
            );
            let must23 = _mm256_and_si256(_mm256_cmpgt_epi8(is_3_4, zero), mask_80);
            error = _mm256_or_si256(error, _mm256_xor_si256(sc, must23));
            // 尾部 `len < 32` 后补了至少 1 个 0x00，所以若尾部有未闭合多字节，
            // 上述 `sc ^ must23` 已在紧随其后的 `0x00` 字节处触发 `TOO_SHORT` / `TWO_CONTS`。
            prev_incomplete = zero;
        }
    }
    error = _mm256_or_si256(error, prev_incomplete);
    _mm256_testz_si256(error, error) != 0
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn validate_utf8_ssse3(bytes: &[u8]) -> bool {
    use std::arch::x86_64::*;

    let zero = _mm_setzero_si128();
    let mask_0f = _mm_set1_epi8(0x0F);
    let mask_80 = _mm_set1_epi8(0x80u8 as i8);
    let b1_hi = unsafe { _mm_loadu_si128(B1_HI.as_ptr() as *const __m128i) };
    let b1_lo = unsafe { _mm_loadu_si128(B1_LO.as_ptr() as *const __m128i) };
    let b2_hi = unsafe { _mm_loadu_si128(B2_HI.as_ptr() as *const __m128i) };
    let thresh_2 = _mm_set1_epi8(0xDFu8 as i8);
    let thresh_3 = _mm_set1_epi8(0xEFu8 as i8);
    let incomplete_max = _mm_setr_epi8(
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        -1,
        0xEFu8 as i8,
        0xDFu8 as i8,
        0xBFu8 as i8,
    );

    let mut error = zero;
    let mut prev_input = zero;
    let mut prev_incomplete = zero;

    let mut ptr = bytes.as_ptr();
    let mut len = bytes.len();

    while len >= 16 {
        // SAFETY: `len >= 16`。
        let input = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        if _mm_movemask_epi8(input) == 0 {
            error = _mm_or_si128(error, prev_incomplete);
        } else {
            let prev1 = _mm_alignr_epi8(input, prev_input, 15);
            let prev2 = _mm_alignr_epi8(input, prev_input, 14);
            let prev3 = _mm_alignr_epi8(input, prev_input, 13);

            let p1_hi = _mm_and_si128(_mm_srli_epi16(prev1, 4), mask_0f);
            let p1_lo = _mm_and_si128(prev1, mask_0f);
            let cur_hi = _mm_and_si128(_mm_srli_epi16(input, 4), mask_0f);

            let sc = _mm_and_si128(
                _mm_and_si128(
                    _mm_shuffle_epi8(b1_hi, p1_hi),
                    _mm_shuffle_epi8(b1_lo, p1_lo),
                ),
                _mm_shuffle_epi8(b2_hi, cur_hi),
            );
            let is_3_4 = _mm_or_si128(
                _mm_subs_epu8(prev2, thresh_2),
                _mm_subs_epu8(prev3, thresh_3),
            );
            let must23 = _mm_and_si128(_mm_cmpgt_epi8(is_3_4, zero), mask_80);
            error = _mm_or_si128(error, _mm_xor_si128(sc, must23));
            prev_incomplete = _mm_subs_epu8(input, incomplete_max);
        }
        prev_input = input;
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }

    if len > 0 {
        let mut tail = [0u8; 16];
        // SAFETY: `len < 16`。
        unsafe { std::ptr::copy_nonoverlapping(ptr, tail.as_mut_ptr(), len) };
        let input = unsafe { _mm_loadu_si128(tail.as_ptr() as *const __m128i) };
        if _mm_movemask_epi8(input) == 0 {
            error = _mm_or_si128(error, prev_incomplete);
        } else {
            let prev1 = _mm_alignr_epi8(input, prev_input, 15);
            let prev2 = _mm_alignr_epi8(input, prev_input, 14);
            let prev3 = _mm_alignr_epi8(input, prev_input, 13);

            let p1_hi = _mm_and_si128(_mm_srli_epi16(prev1, 4), mask_0f);
            let p1_lo = _mm_and_si128(prev1, mask_0f);
            let cur_hi = _mm_and_si128(_mm_srli_epi16(input, 4), mask_0f);

            let sc = _mm_and_si128(
                _mm_and_si128(
                    _mm_shuffle_epi8(b1_hi, p1_hi),
                    _mm_shuffle_epi8(b1_lo, p1_lo),
                ),
                _mm_shuffle_epi8(b2_hi, cur_hi),
            );
            let is_3_4 = _mm_or_si128(
                _mm_subs_epu8(prev2, thresh_2),
                _mm_subs_epu8(prev3, thresh_3),
            );
            let must23 = _mm_and_si128(_mm_cmpgt_epi8(is_3_4, zero), mask_80);
            error = _mm_or_si128(error, _mm_xor_si128(sc, must23));
            prev_incomplete = zero;
        }
    }
    error = _mm_or_si128(error, prev_incomplete);
    _mm_movemask_epi8(_mm_cmpeq_epi8(error, zero)) == 0xFFFF
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn validate_utf8_neon(bytes: &[u8]) -> bool {
    use std::arch::aarch64::*;

    let zero = vdupq_n_u8(0);
    let mask_0f = vdupq_n_u8(0x0F);
    let mask_80 = vdupq_n_u8(0x80);
    let b1_hi = unsafe { vld1q_u8(B1_HI.as_ptr()) };
    let b1_lo = unsafe { vld1q_u8(B1_LO.as_ptr()) };
    let b2_hi = unsafe { vld1q_u8(B2_HI.as_ptr()) };
    let thresh_2 = vdupq_n_u8(0xDF);
    let thresh_3 = vdupq_n_u8(0xEF);
    let inc_arr: [u8; 16] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xEF, 0xDF,
        0xBF,
    ];
    let incomplete_max = unsafe { vld1q_u8(inc_arr.as_ptr()) };

    let mut error = zero;
    let mut prev_input = zero;
    let mut prev_incomplete = zero;

    let mut ptr = bytes.as_ptr();
    let mut len = bytes.len();

    while len >= 16 {
        // SAFETY: `len >= 16`。
        let input = unsafe { vld1q_u8(ptr) };
        if vmaxvq_u8(input) < 0x80 {
            error = vorrq_u8(error, prev_incomplete);
        } else {
            let prev1 = vextq_u8(prev_input, input, 15);
            let prev2 = vextq_u8(prev_input, input, 14);
            let prev3 = vextq_u8(prev_input, input, 13);

            let p1_hi = vshrq_n_u8(prev1, 4);
            let p1_lo = vandq_u8(prev1, mask_0f);
            let cur_hi = vshrq_n_u8(input, 4);

            let sc = vandq_u8(
                vandq_u8(vqtbl1q_u8(b1_hi, p1_hi), vqtbl1q_u8(b1_lo, p1_lo)),
                vqtbl1q_u8(b2_hi, cur_hi),
            );
            let is_3_4 = vorrq_u8(vqsubq_u8(prev2, thresh_2), vqsubq_u8(prev3, thresh_3));
            let must23 = vandq_u8(vcgtq_u8(is_3_4, zero), mask_80);
            error = vorrq_u8(error, veorq_u8(sc, must23));
            prev_incomplete = vqsubq_u8(input, incomplete_max);
        }
        prev_input = input;
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }

    if len > 0 {
        let mut tail = [0u8; 16];
        // SAFETY: `len < 16`。
        unsafe { std::ptr::copy_nonoverlapping(ptr, tail.as_mut_ptr(), len) };
        let input = unsafe { vld1q_u8(tail.as_ptr()) };
        if vmaxvq_u8(input) < 0x80 {
            error = vorrq_u8(error, prev_incomplete);
        } else {
            let prev1 = vextq_u8(prev_input, input, 15);
            let prev2 = vextq_u8(prev_input, input, 14);
            let prev3 = vextq_u8(prev_input, input, 13);

            let p1_hi = vshrq_n_u8(prev1, 4);
            let p1_lo = vandq_u8(prev1, mask_0f);
            let cur_hi = vshrq_n_u8(input, 4);

            let sc = vandq_u8(
                vandq_u8(vqtbl1q_u8(b1_hi, p1_hi), vqtbl1q_u8(b1_lo, p1_lo)),
                vqtbl1q_u8(b2_hi, cur_hi),
            );
            let is_3_4 = vorrq_u8(vqsubq_u8(prev2, thresh_2), vqsubq_u8(prev3, thresh_3));
            let must23 = vandq_u8(vcgtq_u8(is_3_4, zero), mask_80);
            error = vorrq_u8(error, veorq_u8(sc, must23));
            prev_incomplete = zero;
        }
    }
    error = vorrq_u8(error, prev_incomplete);
    vmaxvq_u8(error) == 0
}

/// 硬件加速 UTF-16 LE/BE 解码为 UTF-8（ASCII 码元 SIMD 16/8 路打包，其余与标准库完全一致）。
/// 若 `replace_odd_tail` 为 true，奇数长度末尾剩余的 1 字节追加 U+FFFD（与 `decode_utf_bom` 一致）。
pub(crate) fn decode_utf16(bytes: &[u8], le: bool, replace_odd_tail: bool) -> String {
    let pairs = bytes.len() / 2;
    let mut out = String::with_capacity(pairs);
    let mut i = 0usize;

    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if pairs >= 16 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            i = unsafe { decode_utf16_ascii_prefix_avx2(bytes, le, &mut out) };
        } else if pairs >= 8 && (f & super::FEAT_SSE2) != 0 {
            // SAFETY: 已探测 SSE2。
            i = unsafe { decode_utf16_ascii_prefix_sse2(bytes, le, &mut out) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if pairs >= 8 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            i = unsafe { decode_utf16_ascii_prefix_neon(bytes, le, &mut out) };
        }
    }

    let rest = &bytes[i..];
    let (chunks, rem) = rest.as_chunks::<2>();
    if !chunks.is_empty() {
        let units = chunks.iter().map(|c| {
            if le {
                u16::from_le_bytes(*c)
            } else {
                u16::from_be_bytes(*c)
            }
        });
        for r in char::decode_utf16(units) {
            out.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }
    if replace_odd_tail && !rem.is_empty() {
        out.push(char::REPLACEMENT_CHARACTER);
    }
    out
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn decode_utf16_ascii_prefix_avx2(bytes: &[u8], le: bool, out: &mut String) -> usize {
    use std::arch::x86_64::*;

    let non_ascii = _mm256_set1_epi16(0xFF80u16 as i16);
    let bswap = _mm256_setr_epi8(
        1, 0, 3, 2, 5, 4, 7, 6, 9, 8, 11, 10, 13, 12, 15, 14, 1, 0, 3, 2, 5, 4, 7, 6, 9, 8, 11, 10,
        13, 12, 15, 14,
    );
    let mut pos = 0usize;
    let end = bytes.len() & !1;
    // SAFETY: 每次仅向 `out` 写入已证实全 `< 0x80` 的 ASCII 字节，维护 `String` UTF-8 不变量。
    let vec = unsafe { out.as_mut_vec() };
    while pos + 32 <= end {
        // SAFETY: `pos + 32 <= end <= bytes.len()`。
        let mut v = unsafe { _mm256_loadu_si256(bytes.as_ptr().add(pos) as *const __m256i) };
        if !le {
            v = _mm256_shuffle_epi8(v, bswap);
        }
        if _mm256_testz_si256(v, non_ascii) == 0 {
            break;
        }
        // 16 个 u16 (各 < 0x80) 打包到低 128 位连续 16 字节
        let packed = _mm256_packus_epi16(v, v);
        let perm = _mm256_permute4x64_epi64(packed, 0b11_01_10_00);
        let lo = _mm256_castsi256_si128(perm);
        let cur = vec.len();
        vec.reserve(16);
        // SAFETY: 已预留 16 字节空间，写入 16 个 ASCII 字节后更新长度。
        unsafe {
            _mm_storeu_si128(vec.as_mut_ptr().add(cur) as *mut __m128i, lo);
            vec.set_len(cur + 16);
        }
        pos += 32;
    }
    pos
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn decode_utf16_ascii_prefix_sse2(bytes: &[u8], le: bool, out: &mut String) -> usize {
    use std::arch::x86_64::*;

    let non_ascii = _mm_set1_epi16(0xFF80u16 as i16);
    let mut pos = 0usize;
    let end = bytes.len() & !1;
    // SAFETY: 仅写入已证实全 `< 0x80` 的 ASCII 字节。
    let vec = unsafe { out.as_mut_vec() };
    while pos + 16 <= end {
        // SAFETY: `pos + 16 <= end <= bytes.len()`。
        let mut v = unsafe { _mm_loadu_si128(bytes.as_ptr().add(pos) as *const __m128i) };
        if !le {
            v = _mm_or_si128(_mm_slli_epi16(v, 8), _mm_srli_epi16(v, 8));
        }
        if _mm_movemask_epi8(_mm_cmpeq_epi8(
            _mm_and_si128(v, non_ascii),
            _mm_setzero_si128(),
        )) != 0xFFFF
        {
            break;
        }
        let packed = _mm_packus_epi16(v, v);
        let lo = _mm_cvtsi128_si64(packed) as u64;
        vec.extend_from_slice(&lo.to_le_bytes());
        pos += 16;
    }
    pos
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn decode_utf16_ascii_prefix_neon(bytes: &[u8], le: bool, out: &mut String) -> usize {
    use std::arch::aarch64::*;

    let non_ascii = vdupq_n_u16(0xFF80);
    let mut pos = 0usize;
    let end = bytes.len() & !1;
    // SAFETY: 仅写入已证实全 `< 0x80` 的 ASCII 字节。
    let vec = unsafe { out.as_mut_vec() };
    while pos + 16 <= end {
        // SAFETY: `pos + 16 <= end <= bytes.len()`。
        let raw = unsafe { vld1q_u8(bytes.as_ptr().add(pos)) };
        let v = if le {
            vreinterpretq_u16_u8(raw)
        } else {
            vreinterpretq_u16_u8(vrev16q_u8(raw))
        };
        if vmaxvq_u16(vandq_u16(v, non_ascii)) != 0 {
            break;
        }
        let narrowed = vmovn_u16(v);
        let cur = vec.len();
        vec.reserve(8);
        // SAFETY: 已预留 8 字节，写入 8 个 ASCII 字节。
        unsafe {
            vst1_u8(vec.as_mut_ptr().add(cur), narrowed);
            vec.set_len(cur + 8);
        }
        pos += 16;
    }
    pos
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_validator_matches_std_across_boundaries_and_invalid_sequences() {
        let valid_cases = [
            "".to_string(),
            "hello world".to_string(),
            "a".repeat(65),
            "中文🚀café 日本語 ".repeat(17),
            format!("{}é{}", "x".repeat(31), "y".repeat(33)),
            format!("{}中{}", "x".repeat(30), "y".repeat(35)),
            format!("{}🚀{}", "x".repeat(29), "y".repeat(36)),
            format!("{}🚀", "x".repeat(31)),
            format!("{}中", "x".repeat(15)),
        ];
        for s in &valid_cases {
            let b = s.as_bytes();
            assert!(is_valid_utf8(b), "valid failed: {s:?}");
            assert_eq!(from_utf8(b), Ok(s.as_str()));
            assert!(crate::hw::with_feature_mask(0, || is_valid_utf8(b)));
            #[cfg(target_arch = "x86_64")]
            assert!(crate::hw::with_feature_mask(
                crate::hw::FEAT_SSE2 | crate::hw::FEAT_SSSE3,
                || is_valid_utf8(b)
            ));
        }

        let invalid_cases: Vec<Vec<u8>> = vec![
            vec![0x80],
            vec![0xC0, 0xAF],             // overlong 2B
            vec![0xC1, 0xBF],             // overlong 2B
            vec![0xE0, 0x80, 0xAF],       // overlong 3B
            vec![0xE0, 0x9F, 0xBF],       // overlong 3B
            vec![0xED, 0xA0, 0x80],       // UTF-16 surrogate
            vec![0xED, 0xBF, 0xBF],       // UTF-16 surrogate
            vec![0xF0, 0x8F, 0xBF, 0xBF], // overlong 4B
            vec![0xF4, 0x90, 0x80, 0x80], // > U+10FFFF
            vec![0xF5, 0x80, 0x80, 0x80], // > U+10FFFF
            vec![0xC2],                   // truncated 2B
            vec![0xE2, 0x82],             // truncated 3B
            vec![0xF0, 0x9F, 0x98],       // truncated 4B
            [vec![b'a'; 31], vec![0xC2]].concat(),
            [vec![b'a'; 30], vec![0xE2, 0x82]].concat(),
            [vec![b'a'; 29], vec![0xF0, 0x9F, 0x98]].concat(),
            [vec![b'a'; 31], vec![0xE2, 0x82], vec![b'a'; 32]].concat(),
            [vec![b'a'; 15], vec![0xED, 0xA0, 0x80], vec![b'a'; 16]].concat(),
            [vec![b'a'; 31], vec![0xC2, 0xA0, 0x80], vec![b'a'; 32]].concat(),
        ];
        for b in &invalid_cases {
            assert!(!is_valid_utf8(b), "invalid passed: {b:02x?}");
            assert!(from_utf8(b).is_err());
            assert!(!crate::hw::with_feature_mask(0, || is_valid_utf8(b)));
            #[cfg(target_arch = "x86_64")]
            assert!(!crate::hw::with_feature_mask(
                crate::hw::FEAT_SSE2 | crate::hw::FEAT_SSSE3,
                || is_valid_utf8(b)
            ));
        }

        // 穷举所有 [0x80..=0xFF, 0x00..=0xFF] 跨 16 B / 32 B 边界组合，与 std 逐一比对
        let masks: &[u8] = {
            #[cfg(target_arch = "x86_64")]
            {
                &[0xFF, crate::hw::FEAT_SSE2 | crate::hw::FEAT_SSSE3, 0]
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                &[0xFF, 0]
            }
        };
        for &mask in masks {
            crate::hw::with_feature_mask(mask, || {
                for b0 in 0x80u8..=0xFF {
                    for b1 in 0u8..=0xFF {
                        for pref in [15usize, 31] {
                            let mut v = vec![b'a'; pref + 18];
                            v[pref] = b0;
                            v[pref + 1] = b1;
                            assert_eq!(
                                is_valid_utf8(&v),
                                std::str::from_utf8(&v).is_ok(),
                                "mask={mask:#x} pref={pref} [{b0:#x},{b1:#x}]"
                            );
                        }
                    }
                }
            });
        }
    }

    #[test]
    fn utf16_simd_matches_std() {
        let sample = format!(
            "{} — 中文🚀{}",
            "Hello ASCII world 0123456789! ".repeat(5),
            "tail".repeat(10)
        );
        for le in [true, false] {
            let mut raw = Vec::new();
            for u in sample.encode_utf16() {
                raw.extend_from_slice(&if le { u.to_le_bytes() } else { u.to_be_bytes() });
            }
            assert_eq!(decode_utf16(&raw, le, false), sample);
            assert_eq!(
                crate::hw::with_feature_mask(0, || decode_utf16(&raw, le, false)),
                sample
            );
            #[cfg(target_arch = "x86_64")]
            assert_eq!(
                crate::hw::with_feature_mask(crate::hw::FEAT_SSE2, || decode_utf16(
                    &raw, le, false
                )),
                sample
            );
            raw.push(0x42);
            assert_eq!(decode_utf16(&raw, le, true), format!("{sample}\u{FFFD}"));
            assert_eq!(decode_utf16(&raw, le, false), sample);
        }
    }
}
