//! 硬件自适应 SIMD 字节分类与结构掩码扫描内核。
//!
//! - 2-nibble `vpshufb` / `vqtbl1q_u8` 字符类查找（Langdale & Lemire, VLDB 2019）：
//!   将 256 个字节按高低 4 位拆解为 2 张 16 字节表，`LO[b & 0xF] & HI[b >> 4] != 0`
//!   零误报精确判定集合成员，覆盖 Markdown 转义、单元格归一化、融合转义+归一化及 RTF 分隔符。
//! - 64 B AVX2 / SSE2 / NEON 结构位图提取：用于 CSV 批量分隔符/引号/换行定位。
//! - 单遍双/三字符扫描：XML `<`/`&`、标签 `>`/`"`/`'`、TAR 512 B 全零块、换行计数。

/// Markdown 行内转义字符集：`\` `` ` `` `*` `_` `[` `]` `<` `>`。
/// 高半字节集合 `{2, 3, 5, 6}`（4 位，零误报）。
const MD_ESC_LO: [u8; 16] = [
    0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0: 0x60 '`'
    0x00, 0x00, 0x01, 0x04, 0x06, 0x04, 0x02,
    0x04, // A:'*', B:'[', C:'<','\', D:']', E:'>', F:'_'
];
const MD_ESC_HI: [u8; 16] = [
    0x00, 0x00, 0x01, 0x02, 0x00, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// 表格单元格特殊字符集：`maybe_space(b) | (b == b'|')`。
/// 集合：`0x09..=0x0D`, `0x20`, `0x7C`, `0xC2`, `0xE1..=0xE3`；高半字节 `{0, 2, 7, C, E}`（5 位，零误报）。
const CELL_LO: [u8; 16] = [
    0x02, 0x10, 0x18, 0x10, 0x00, 0x00, 0x00, 0x00, // 0:' ', 1:0xE1, 2:0xC2/0xE2, 3:0xE3
    0x00, 0x01, 0x01, 0x01, 0x05, 0x01, 0x00, 0x00, // 9..D: \t\n\x0b\x0c\r, C:'|'
];
const CELL_HI: [u8; 16] = [
    0x01, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x10, 0x00,
];

/// 融合字符集：`MD_ESC ∪ CELL`（精确占满 8 位，零误报）。
/// 高半字节映射：bit0=0, bit1=2, bit2=3, bit3=5, bit4=6, bit5=7, bit6=C, bit7=E。
const FUSED_LO: [u8; 16] = [
    0x12, // 0: 0x20 ' ' (b1), 0x60 '`' (b4)
    0x80, // 1: 0xE1 (b7)
    0xC0, // 2: 0xC2 (b6), 0xE2 (b7)
    0x80, // 3: 0xE3 (b7)
    0x00, 0x00, 0x00, 0x00, 0x00, // 4..8
    0x01, // 9: 0x09 '\t' (b0)
    0x03, // A: 0x0A '\n' (b0), 0x2A '*' (b1)
    0x09, // B: 0x0B (b0), 0x5B '[' (b3)
    0x2D, // C: 0x0C (b0), 0x3C '<' (b2), 0x5C '\' (b3), 0x7C '|' (b5)
    0x09, // D: 0x0D '\r' (b0), 0x5D ']' (b3)
    0x04, // E: 0x3E '>' (b2)
    0x08, // F: 0x5F '_' (b3)
];
const FUSED_HI: [u8; 16] = [
    0x01, 0x00, 0x02, 0x04, 0x00, 0x08, 0x10, 0x20, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x80, 0x00,
];

/// 去除空格 `0x20` 后的融合特殊字符集：`MD_ESC ∪ (CELL \ {' '})`（精确 8 位，零误报）。
const HARD_LO: [u8; 16] = [
    0x10, // 0: 仅 0x60 '`' (b4)，不含 0x20 ' '
    0x80, // 1: 0xE1
    0xC0, // 2: 0xC2, 0xE2
    0x80, // 3: 0xE3
    0x00, 0x00, 0x00, 0x00, 0x00, // 4..8
    0x01, // 9: '\t'
    0x03, // A: '\n', '*'
    0x09, // B: 0x0B, '['
    0x2D, // C: 0x0C, '<', '\\', '|'
    0x09, // D: '\r', ']'
    0x04, // E: '>'
    0x08, // F: '_'
];

/// RTF 分隔字符集：`{` (0x7B), `}` (0x7D), `\` (0x5C), `\n` (0x0A), `\r` (0x0D)。
/// 高半字节 `{0, 5, 7}`（3 位，零误报）。
const RTF_LO: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x04, 0x02, 0x05, 0x00, 0x00,
];
const RTF_HI: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// 查找第一个需要 Markdown 行内转义的字节位置。
#[inline]
pub(crate) fn find_md_escape(b: &[u8]) -> Option<usize> {
    find_nibble_class(b, &MD_ESC_LO, &MD_ESC_HI)
}

/// 查找第一个单元格特殊字节（`maybe_space` 或 `|`）。
#[inline]
pub(crate) fn find_cell_special(b: &[u8]) -> Option<usize> {
    find_nibble_class(b, &CELL_LO, &CELL_HI)
}

/// 融合查找第一个需要 Markdown 转义或单元格归一化的字节。
#[inline]
pub(crate) fn find_cell_or_escape(b: &[u8]) -> Option<usize> {
    find_nibble_class(b, &FUSED_LO, &FUSED_HI)
}

/// 查找第一个 RTF 结构分隔符（`{`、`}`、`\`、`\r`、`\n`）。
#[inline]
pub(crate) fn find_rtf_delim(b: &[u8]) -> Option<usize> {
    find_nibble_class(b, &RTF_LO, &RTF_HI)
}

#[inline]
fn find_nibble_class(b: &[u8], lo: &[u8; 16], hi: &[u8; 16]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if b.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { find_nibble_avx2(b, lo, hi) };
        }
        if b.len() >= 16 && (f & super::FEAT_SSSE3) != 0 {
            // SAFETY: 已探测 SSSE3。
            return unsafe { find_nibble_ssse3(b, lo, hi) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { find_nibble_neon(b, lo, hi) };
        }
    }
    find_nibble_scalar(b, lo, hi)
}

#[inline]
fn find_nibble_scalar(b: &[u8], lo: &[u8; 16], hi: &[u8; 16]) -> Option<usize> {
    for (i, &c) in b.iter().enumerate() {
        if (lo[(c & 0x0F) as usize] & hi[(c >> 4) as usize]) != 0 {
            return Some(i);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_nibble_avx2(b: &[u8], lo: &[u8; 16], hi: &[u8; 16]) -> Option<usize> {
    use std::arch::x86_64::*;

    let vlo =
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(lo.as_ptr() as *const __m128i) });
    let vhi =
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(hi.as_ptr() as *const __m128i) });
    let mask_0f = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();

    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`。
        let v = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let l = _mm256_shuffle_epi8(vlo, _mm256_and_si256(v, mask_0f));
        let h = _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(v, 4), mask_0f));
        let hit = _mm256_and_si256(l, h);
        let eq0 = _mm256_cmpeq_epi8(hit, zero);
        let mask = !(_mm256_movemask_epi8(eq0) as u32);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    // 尾部：若总长 >= 32 可做末尾重叠 32 B 加载（零额外越界，因为起点 = len - 32 >= 0）
    if i < len && len >= 32 {
        let start = len - 32;
        // SAFETY: `len >= 32`，`[ptr + start .. ptr + len)` 严格在切片内。
        let v = unsafe { _mm256_loadu_si256(ptr.add(start) as *const __m256i) };
        let l = _mm256_shuffle_epi8(vlo, _mm256_and_si256(v, mask_0f));
        let h = _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(v, 4), mask_0f));
        let hit = _mm256_and_si256(l, h);
        let eq0 = _mm256_cmpeq_epi8(hit, zero);
        let skip = i - start;
        let mask = (!(_mm256_movemask_epi8(eq0) as u32)) >> skip;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        return None;
    }
    find_nibble_scalar(&b[i..], lo, hi).map(|k| i + k)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn find_nibble_ssse3(b: &[u8], lo: &[u8; 16], hi: &[u8; 16]) -> Option<usize> {
    use std::arch::x86_64::*;

    let vlo = unsafe { _mm_loadu_si128(lo.as_ptr() as *const __m128i) };
    let vhi = unsafe { _mm_loadu_si128(hi.as_ptr() as *const __m128i) };
    let mask_0f = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();

    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len`。
        let v = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
        let l = _mm_shuffle_epi8(vlo, _mm_and_si128(v, mask_0f));
        let h = _mm_shuffle_epi8(vhi, _mm_and_si128(_mm_srli_epi16(v, 4), mask_0f));
        let hit = _mm_and_si128(l, h);
        let eq0 = _mm_cmpeq_epi8(hit, zero);
        let mask = (!(_mm_movemask_epi8(eq0) as u32)) & 0xFFFF;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 16;
    }
    find_nibble_scalar(&b[i..], lo, hi).map(|k| i + k)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn find_nibble_neon(b: &[u8], lo: &[u8; 16], hi: &[u8; 16]) -> Option<usize> {
    use std::arch::aarch64::*;

    let vlo = unsafe { vld1q_u8(lo.as_ptr()) };
    let vhi = unsafe { vld1q_u8(hi.as_ptr()) };
    let mask_0f = vdupq_n_u8(0x0F);

    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len`。
        let v = unsafe { vld1q_u8(ptr.add(i)) };
        let l = vqtbl1q_u8(vlo, vandq_u8(v, mask_0f));
        let h = vqtbl1q_u8(vhi, vshrq_n_u8(v, 4));
        let hit = vandq_u8(l, h);
        if vmaxvq_u8(hit) != 0 {
            let mut lanes = [0u8; 16];
            // SAFETY: 栈数组 16 B 有效。
            unsafe { vst1q_u8(lanes.as_mut_ptr(), hit) };
            for (k, &x) in lanes.iter().enumerate() {
                if x != 0 {
                    return Some(i + k);
                }
            }
        }
        i += 16;
    }
    find_nibble_scalar(&b[i..], lo, hi).map(|k| i + k)
}

/// 单遍查找 `<` 或 `&`（XML 文本节点快路径：先碰到 `<` 说明整段不含 `&`，无需二次扫描）。
#[inline]
pub(crate) fn find_lt_or_amp(b: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if b.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { find_any2_avx2(b, b'<', b'&') };
        }
        if b.len() >= 16 && (f & super::FEAT_SSE2) != 0 {
            // SAFETY: 已探测 SSE2。
            return unsafe { find_any2_sse2(b, b'<', b'&') };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { find_any2_neon(b, b'<', b'&') };
        }
    }
    memchr::memchr2(b'<', b'&', b)
}

/// 单遍查找 XML 标签分隔符：`>`、`"` 或 `'`。
#[inline]
pub(crate) fn find_tag_delim(b: &[u8]) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if b.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { find_any3_avx2(b, b'>', b'"', b'\'') };
        }
        if b.len() >= 16 && (f & super::FEAT_SSE2) != 0 {
            // SAFETY: 已探测 SSE2。
            return unsafe { find_any3_sse2(b, b'>', b'"', b'\'') };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { find_any3_neon(b, b'>', b'"', b'\'') };
        }
    }
    memchr::memchr3(b'>', b'"', b'\'', b)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_any2_avx2(b: &[u8], n1: u8, n2: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let v1 = _mm256_set1_epi8(n1 as i8);
    let v2 = _mm256_set1_epi8(n2 as i8);
    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`。
        let x = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let m = _mm256_or_si256(_mm256_cmpeq_epi8(x, v1), _mm256_cmpeq_epi8(x, v2));
        let mask = _mm256_movemask_epi8(m) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    if i < len && len >= 32 {
        let start = len - 32;
        // SAFETY: `len >= 32`。
        let x = unsafe { _mm256_loadu_si256(ptr.add(start) as *const __m256i) };
        let m = _mm256_or_si256(_mm256_cmpeq_epi8(x, v1), _mm256_cmpeq_epi8(x, v2));
        let mask = (_mm256_movemask_epi8(m) as u32) >> (i - start);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        return None;
    }
    memchr::memchr2(n1, n2, &b[i..]).map(|k| i + k)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_any2_sse2(b: &[u8], n1: u8, n2: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let v1 = _mm_set1_epi8(n1 as i8);
    let v2 = _mm_set1_epi8(n2 as i8);
    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len`。
        let x = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
        let m = _mm_or_si128(_mm_cmpeq_epi8(x, v1), _mm_cmpeq_epi8(x, v2));
        let mask = _mm_movemask_epi8(m) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 16;
    }
    memchr::memchr2(n1, n2, &b[i..]).map(|k| i + k)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn find_any2_neon(b: &[u8], n1: u8, n2: u8) -> Option<usize> {
    use std::arch::aarch64::*;
    let v1 = vdupq_n_u8(n1);
    let v2 = vdupq_n_u8(n2);
    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len`。
        let x = unsafe { vld1q_u8(ptr.add(i)) };
        let m = vorrq_u8(vceqq_u8(x, v1), vceqq_u8(x, v2));
        if vmaxvq_u8(m) != 0 {
            let mut lanes = [0u8; 16];
            unsafe { vst1q_u8(lanes.as_mut_ptr(), m) };
            for (k, &v) in lanes.iter().enumerate() {
                if v != 0 {
                    return Some(i + k);
                }
            }
        }
        i += 16;
    }
    memchr::memchr2(n1, n2, &b[i..]).map(|k| i + k)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn find_any3_avx2(b: &[u8], n1: u8, n2: u8, n3: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let v1 = _mm256_set1_epi8(n1 as i8);
    let v2 = _mm256_set1_epi8(n2 as i8);
    let v3 = _mm256_set1_epi8(n3 as i8);
    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 32 <= len {
        // SAFETY: `i + 32 <= len`。
        let x = unsafe { _mm256_loadu_si256(ptr.add(i) as *const __m256i) };
        let m = _mm256_or_si256(
            _mm256_or_si256(_mm256_cmpeq_epi8(x, v1), _mm256_cmpeq_epi8(x, v2)),
            _mm256_cmpeq_epi8(x, v3),
        );
        let mask = _mm256_movemask_epi8(m) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 32;
    }
    if i < len && len >= 32 {
        let start = len - 32;
        // SAFETY: `len >= 32`。
        let x = unsafe { _mm256_loadu_si256(ptr.add(start) as *const __m256i) };
        let m = _mm256_or_si256(
            _mm256_or_si256(_mm256_cmpeq_epi8(x, v1), _mm256_cmpeq_epi8(x, v2)),
            _mm256_cmpeq_epi8(x, v3),
        );
        let mask = (_mm256_movemask_epi8(m) as u32) >> (i - start);
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        return None;
    }
    memchr::memchr3(n1, n2, n3, &b[i..]).map(|k| i + k)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn find_any3_sse2(b: &[u8], n1: u8, n2: u8, n3: u8) -> Option<usize> {
    use std::arch::x86_64::*;
    let v1 = _mm_set1_epi8(n1 as i8);
    let v2 = _mm_set1_epi8(n2 as i8);
    let v3 = _mm_set1_epi8(n3 as i8);
    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len`。
        let x = unsafe { _mm_loadu_si128(ptr.add(i) as *const __m128i) };
        let m = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(x, v1), _mm_cmpeq_epi8(x, v2)),
            _mm_cmpeq_epi8(x, v3),
        );
        let mask = _mm_movemask_epi8(m) as u32;
        if mask != 0 {
            return Some(i + mask.trailing_zeros() as usize);
        }
        i += 16;
    }
    memchr::memchr3(n1, n2, n3, &b[i..]).map(|k| i + k)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn find_any3_neon(b: &[u8], n1: u8, n2: u8, n3: u8) -> Option<usize> {
    use std::arch::aarch64::*;
    let v1 = vdupq_n_u8(n1);
    let v2 = vdupq_n_u8(n2);
    let v3 = vdupq_n_u8(n3);
    let mut i = 0usize;
    let len = b.len();
    let ptr = b.as_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len`。
        let x = unsafe { vld1q_u8(ptr.add(i)) };
        let m = vorrq_u8(vorrq_u8(vceqq_u8(x, v1), vceqq_u8(x, v2)), vceqq_u8(x, v3));
        if vmaxvq_u8(m) != 0 {
            let mut lanes = [0u8; 16];
            unsafe { vst1q_u8(lanes.as_mut_ptr(), m) };
            for (k, &v) in lanes.iter().enumerate() {
                if v != 0 {
                    return Some(i + k);
                }
            }
        }
        i += 16;
    }
    memchr::memchr3(n1, n2, n3, &b[i..]).map(|k| i + k)
}

/// 64 字节 CSV 结构与单元格字符类位图（每 1 位对应 1 字节）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CsvMask64 {
    pub(crate) delim: u64,
    pub(crate) lf: u64,
    pub(crate) cr: u64,
    pub(crate) quote: u64,
    /// `MD_ESC ∪ (CELL \ {' '})` 位图：为 0 时不含任何需转义或换行/竖线/非空格空白字节。
    pub(crate) hard: u64,
    /// ASCII 空格 `' '` (0x20) 位图：结合 `hard` 可在 O(1) 位运算内判定单元格是否恒等直拷。
    pub(crate) space: u64,
}

/// 一次性提取 64 字节切片中的 CSV 分隔符、LF、CR、引号以及单元格特殊字节位图。
#[inline]
pub(crate) fn csv_masks_64(chunk: &[u8; 64], delim: u8) -> CsvMask64 {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { csv_masks_64_avx2(chunk, delim) };
        }
        if (f & super::FEAT_SSSE3) != 0 {
            // SAFETY: 已探测 SSSE3。
            return unsafe { csv_masks_64_ssse3(chunk, delim) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { csv_masks_64_neon(chunk, delim) };
        }
    }
    csv_masks_64_scalar(chunk, delim)
}

#[inline]
fn csv_masks_64_scalar(chunk: &[u8; 64], delim: u8) -> CsvMask64 {
    let (mut dm, mut lm, mut cm, mut qm, mut hm, mut sm) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for (i, &b) in chunk.iter().enumerate() {
        let bit = 1u64 << i;
        if b == delim {
            dm |= bit;
        } else if b == b'\n' {
            lm |= bit;
        } else if b == b'\r' {
            cm |= bit;
        } else if b == b'"' {
            qm |= bit;
        }
        if b == b' ' {
            sm |= bit;
        } else if (HARD_LO[(b & 0x0F) as usize] & FUSED_HI[(b >> 4) as usize]) != 0 {
            hm |= bit;
        }
    }
    CsvMask64 {
        delim: dm,
        lf: lm,
        cr: cm,
        quote: qm,
        hard: hm,
        space: sm,
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn csv_masks_64_avx2(chunk: &[u8; 64], delim: u8) -> CsvMask64 {
    use std::arch::x86_64::*;
    let ptr = chunk.as_ptr();
    // SAFETY: `chunk` 精确长 64 B。
    let a = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
    let b = unsafe { _mm256_loadu_si256(ptr.add(32) as *const __m256i) };
    let vd = _mm256_set1_epi8(delim as i8);
    let vl = _mm256_set1_epi8(b'\n' as i8);
    let vc = _mm256_set1_epi8(b'\r' as i8);
    let vq = _mm256_set1_epi8(b'"' as i8);
    let vs = _mm256_set1_epi8(b' ' as i8);

    let dm = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, vd)) as u32 as u64)
        | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, vd)) as u32 as u64) << 32);
    let lm = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, vl)) as u32 as u64)
        | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, vl)) as u32 as u64) << 32);
    let cm = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, vc)) as u32 as u64)
        | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, vc)) as u32 as u64) << 32);
    let qm = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, vq)) as u32 as u64)
        | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, vq)) as u32 as u64) << 32);
    let sm = (_mm256_movemask_epi8(_mm256_cmpeq_epi8(a, vs)) as u32 as u64)
        | ((_mm256_movemask_epi8(_mm256_cmpeq_epi8(b, vs)) as u32 as u64) << 32);

    let vlo =
        _mm256_broadcastsi128_si256(unsafe { _mm_loadu_si128(HARD_LO.as_ptr() as *const __m128i) });
    let vhi = _mm256_broadcastsi128_si256(unsafe {
        _mm_loadu_si128(FUSED_HI.as_ptr() as *const __m128i)
    });
    let m0f = _mm256_set1_epi8(0x0F);
    let zero = _mm256_setzero_si256();

    let ha = _mm256_and_si256(
        _mm256_shuffle_epi8(vlo, _mm256_and_si256(a, m0f)),
        _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(a, 4), m0f)),
    );
    let hb = _mm256_and_si256(
        _mm256_shuffle_epi8(vlo, _mm256_and_si256(b, m0f)),
        _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(b, 4), m0f)),
    );
    let hm = ((!(_mm256_movemask_epi8(_mm256_cmpeq_epi8(ha, zero)) as u32)) as u64)
        | (((!(_mm256_movemask_epi8(_mm256_cmpeq_epi8(hb, zero)) as u32)) as u64) << 32);

    CsvMask64 {
        delim: dm,
        lf: lm,
        cr: cm,
        quote: qm,
        hard: hm,
        space: sm,
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn csv_masks_64_ssse3(chunk: &[u8; 64], delim: u8) -> CsvMask64 {
    use std::arch::x86_64::*;
    let ptr = chunk.as_ptr();
    let vd = _mm_set1_epi8(delim as i8);
    let vl = _mm_set1_epi8(b'\n' as i8);
    let vc = _mm_set1_epi8(b'\r' as i8);
    let vq = _mm_set1_epi8(b'"' as i8);
    let vs = _mm_set1_epi8(b' ' as i8);
    let vlo = unsafe { _mm_loadu_si128(HARD_LO.as_ptr() as *const __m128i) };
    let vhi = unsafe { _mm_loadu_si128(FUSED_HI.as_ptr() as *const __m128i) };
    let m0f = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let (mut dm, mut lm, mut cm, mut qm, mut hm, mut sm) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for k in 0..4usize {
        // SAFETY: `k * 16 + 16 <= 64`。
        let x = unsafe { _mm_loadu_si128(ptr.add(k * 16) as *const __m128i) };
        let sh = k * 16;
        dm |= (_mm_movemask_epi8(_mm_cmpeq_epi8(x, vd)) as u32 as u64) << sh;
        lm |= (_mm_movemask_epi8(_mm_cmpeq_epi8(x, vl)) as u32 as u64) << sh;
        cm |= (_mm_movemask_epi8(_mm_cmpeq_epi8(x, vc)) as u32 as u64) << sh;
        qm |= (_mm_movemask_epi8(_mm_cmpeq_epi8(x, vq)) as u32 as u64) << sh;
        sm |= (_mm_movemask_epi8(_mm_cmpeq_epi8(x, vs)) as u32 as u64) << sh;
        let h = _mm_and_si128(
            _mm_shuffle_epi8(vlo, _mm_and_si128(x, m0f)),
            _mm_shuffle_epi8(vhi, _mm_and_si128(_mm_srli_epi16(x, 4), m0f)),
        );
        let hbits = ((!(_mm_movemask_epi8(_mm_cmpeq_epi8(h, zero)) as u32)) & 0xFFFF) as u64;
        hm |= hbits << sh;
    }
    CsvMask64 {
        delim: dm,
        lf: lm,
        cr: cm,
        quote: qm,
        hard: hm,
        space: sm,
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn csv_masks_64_neon(chunk: &[u8; 64], delim: u8) -> CsvMask64 {
    use std::arch::aarch64::*;
    let ptr = chunk.as_ptr();
    let bit_mask: [u8; 16] = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    let bm = unsafe { vld1q_u8(bit_mask.as_ptr()) };
    let vd = vdupq_n_u8(delim);
    let vl = vdupq_n_u8(b'\n');
    let vc = vdupq_n_u8(b'\r');
    let vq = vdupq_n_u8(b'"');
    let vs = vdupq_n_u8(b' ');
    let vlo = unsafe { vld1q_u8(HARD_LO.as_ptr()) };
    let vhi = unsafe { vld1q_u8(FUSED_HI.as_ptr()) };
    let m0f = vdupq_n_u8(0x0F);
    let zero = vdupq_n_u8(0);
    let movemask16 = |cmp: uint8x16_t| -> u64 {
        let m = vandq_u8(cmp, bm);
        let lo = vaddv_u8(vget_low_u8(m)) as u64;
        let hi = vaddv_u8(vget_high_u8(m)) as u64;
        lo | (hi << 8)
    };
    let (mut dm, mut lm, mut cm, mut qm, mut hm, mut sm) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    for k in 0..4usize {
        // SAFETY: `k * 16 + 16 <= 64`。
        let x = unsafe { vld1q_u8(ptr.add(k * 16)) };
        let sh = k * 16;
        dm |= movemask16(vceqq_u8(x, vd)) << sh;
        lm |= movemask16(vceqq_u8(x, vl)) << sh;
        cm |= movemask16(vceqq_u8(x, vc)) << sh;
        qm |= movemask16(vceqq_u8(x, vq)) << sh;
        sm |= movemask16(vceqq_u8(x, vs)) << sh;
        let h = vandq_u8(
            vqtbl1q_u8(vlo, vandq_u8(x, m0f)),
            vqtbl1q_u8(vhi, vshrq_n_u8(x, 4)),
        );
        hm |= movemask16(vmvnq_u8(vceqq_u8(h, zero))) << sh;
    }
    CsvMask64 {
        delim: dm,
        lf: lm,
        cr: cm,
        quote: qm,
        hard: hm,
        space: sm,
    }
}

/// 硬件加速全零块检测（用于 TAR 512 B 结束块等场景）。
#[inline]
pub(crate) fn is_all_zero(b: &[u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if b.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { is_all_zero_avx2(b) };
        }
        if b.len() >= 16 && (f & super::FEAT_SSE2) != 0 {
            // SAFETY: 已探测 SSE2。
            return unsafe { is_all_zero_sse2(b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { is_all_zero_neon(b) };
        }
    }
    is_all_zero_scalar(b)
}

#[inline]
fn is_all_zero_scalar(b: &[u8]) -> bool {
    let (chunks, tail) = b.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0) && tail.iter().all(|&x| x == 0)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_all_zero_avx2(b: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    while len >= 64 {
        // SAFETY: `len >= 64`。
        let v0 = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        let v1 = unsafe { _mm256_loadu_si256(ptr.add(32) as *const __m256i) };
        let o = _mm256_or_si256(v0, v1);
        if _mm256_testz_si256(o, o) == 0 {
            return false;
        }
        ptr = unsafe { ptr.add(64) };
        len -= 64;
    }
    while len >= 32 {
        // SAFETY: `len >= 32`。
        let v = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        if _mm256_testz_si256(v, v) == 0 {
            return false;
        }
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }
    // SAFETY: 剩余尾部在边界内。
    is_all_zero_scalar(unsafe { std::slice::from_raw_parts(ptr, len) })
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn is_all_zero_sse2(b: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let zero = _mm_setzero_si128();
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        if _mm_movemask_epi8(_mm_cmpeq_epi8(v, zero)) != 0xFFFF {
            return false;
        }
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    // SAFETY: 剩余尾部有效。
    is_all_zero_scalar(unsafe { std::slice::from_raw_parts(ptr, len) })
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn is_all_zero_neon(b: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    while len >= 32 {
        // SAFETY: `len >= 32`。
        let v0 = unsafe { vld1q_u8(ptr) };
        let v1 = unsafe { vld1q_u8(ptr.add(16)) };
        if vmaxvq_u8(vorrq_u8(v0, v1)) != 0 {
            return false;
        }
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { vld1q_u8(ptr) };
        if vmaxvq_u8(v) != 0 {
            return false;
        }
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    // SAFETY: 剩余尾部有效。
    is_all_zero_scalar(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// 硬件加速字节计数（用于行数统计等）。
#[inline]
pub(crate) fn count_byte(b: &[u8], needle: u8) -> usize {
    #[cfg(target_arch = "x86_64")]
    {
        if b.len() >= 32 && (super::features() & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { count_byte_avx2(b, needle) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { count_byte_neon(b, needle) };
        }
    }
    memchr::memchr_iter(needle, b).count()
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn count_byte_avx2(b: &[u8], needle: u8) -> usize {
    use std::arch::x86_64::*;
    let vn = _mm256_set1_epi8(needle as i8);
    let zero = _mm256_setzero_si256();
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    let mut total = 0usize;
    while len >= 32 {
        let mut acc = zero;
        let blocks = (len / 32).min(255);
        for _ in 0..blocks {
            // SAFETY: `blocks * 32 <= len`。
            let v = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
            // `cmpeq` 命中为 0xFF (-1)，`sub(acc, 0xFF)` 等价于 +1（最多 255 次不溢出）
            acc = _mm256_sub_epi8(acc, _mm256_cmpeq_epi8(v, vn));
            ptr = unsafe { ptr.add(32) };
        }
        len -= blocks * 32;
        let sad = _mm256_sad_epu8(acc, zero);
        let lo = _mm256_castsi256_si128(sad);
        let hi = _mm256_extracti128_si256(sad, 1);
        let sum = _mm_add_epi64(lo, hi);
        let a = _mm_cvtsi128_si64(sum) as u64;
        let c = _mm_cvtsi128_si64(_mm_srli_si128(sum, 8)) as u64;
        total += (a + c) as usize;
    }
    // SAFETY: 剩余尾部有效。
    let tail = unsafe { std::slice::from_raw_parts(ptr, len) };
    total + tail.iter().filter(|&&x| x == needle).count()
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn count_byte_neon(b: &[u8], needle: u8) -> usize {
    use std::arch::aarch64::*;
    let vn = vdupq_n_u8(needle);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    let mut total = 0usize;
    while len >= 16 {
        let mut acc = vdupq_n_u8(0);
        let blocks = (len / 16).min(255);
        for _ in 0..blocks {
            // SAFETY: `blocks * 16 <= len`。
            let v = unsafe { vld1q_u8(ptr) };
            acc = vsubq_u8(acc, vceqq_u8(v, vn));
            ptr = unsafe { ptr.add(16) };
        }
        len -= blocks * 16;
        total += vaddlvq_u8(acc) as usize;
    }
    // SAFETY: 剩余尾部有效。
    let tail = unsafe { std::slice::from_raw_parts(ptr, len) };
    total + tail.iter().filter(|&&x| x == needle).count()
}

/// 判断纯文本字节串是否满足 `md::squeeze(s) == s`（严格充分条件：纯 ASCII、无 `\t\n\x0b\x0c\r`、
/// 首尾非空格、无连续两个空格 `"  "`）。命中时调用方可直接整段拷贝，省去逐词压缩循环。
#[inline]
pub(crate) fn is_clean_squeezed(b: &[u8]) -> bool {
    if b.is_empty() {
        return true;
    }
    if b[0] == b' ' || b[b.len() - 1] == b' ' {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if b.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { is_clean_squeezed_avx2(b) };
        }
        if b.len() >= 16 && (f & super::FEAT_SSE2) != 0 {
            // SAFETY: 已探测 SSE2。
            return unsafe { is_clean_squeezed_sse2(b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { is_clean_squeezed_neon(b) };
        }
    }
    is_clean_squeezed_scalar(b, false)
}

#[inline]
fn is_clean_squeezed_scalar(b: &[u8], mut prev_sp: bool) -> bool {
    for &c in b {
        if c >= 0x80 || (0x09..=0x0D).contains(&c) {
            return false;
        }
        if c == b' ' {
            if prev_sp {
                return false;
            }
            prev_sp = true;
        } else {
            prev_sp = false;
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_clean_squeezed_avx2(b: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let v_sp = _mm256_set1_epi8(b' ' as i8);
    let v_08 = _mm256_set1_epi8(0x08);
    let v_0e = _mm256_set1_epi8(0x0E);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    let mut prev_sp = 0u32;
    while len >= 32 {
        // SAFETY: `len >= 32`。
        let v = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
        let ws = _mm256_and_si256(_mm256_cmpgt_epi8(v, v_08), _mm256_cmpgt_epi8(v_0e, v));
        if _mm256_testz_si256(ws, ws) == 0 {
            return false;
        }
        let sp = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_sp)) as u32;
        if (sp & ((sp << 1) | prev_sp)) != 0 {
            return false;
        }
        prev_sp = sp >> 31;
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }
    // SAFETY: 剩余尾部有效。
    is_clean_squeezed_scalar(
        unsafe { std::slice::from_raw_parts(ptr, len) },
        prev_sp != 0,
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn is_clean_squeezed_sse2(b: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let v_sp = _mm_set1_epi8(b' ' as i8);
    let v_08 = _mm_set1_epi8(0x08);
    let v_0e = _mm_set1_epi8(0x0E);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    let mut prev_sp = 0u32;
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        if _mm_movemask_epi8(v) != 0 {
            return false;
        }
        let ws = _mm_and_si128(_mm_cmpgt_epi8(v, v_08), _mm_cmpgt_epi8(v_0e, v));
        if _mm_movemask_epi8(ws) != 0 {
            return false;
        }
        let sp = _mm_movemask_epi8(_mm_cmpeq_epi8(v, v_sp)) as u32;
        if (sp & ((sp << 1) | prev_sp)) != 0 {
            return false;
        }
        prev_sp = sp >> 15;
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    // SAFETY: 剩余尾部有效。
    is_clean_squeezed_scalar(
        unsafe { std::slice::from_raw_parts(ptr, len) },
        prev_sp != 0,
    )
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn is_clean_squeezed_neon(b: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let v_sp = vdupq_n_u8(b' ');
    let v_09 = vdupq_n_u8(0x09);
    let v_0d = vdupq_n_u8(0x0D);
    let mut prev_sp = vdupq_n_u8(0);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { vld1q_u8(ptr) };
        if vmaxvq_u8(v) >= 0x80 {
            return false;
        }
        let ws = vandq_u8(vcgeq_u8(v, v_09), vcleq_u8(v, v_0d));
        if vmaxvq_u8(ws) != 0 {
            return false;
        }
        let sp = vceqq_u8(v, v_sp);
        let shifted = vextq_u8(prev_sp, sp, 15);
        if vmaxvq_u8(vandq_u8(sp, shifted)) != 0 {
            return false;
        }
        prev_sp = sp;
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    let last_sp = vgetq_lane_u8::<15>(prev_sp) != 0;
    // SAFETY: 剩余尾部有效。
    is_clean_squeezed_scalar(unsafe { std::slice::from_raw_parts(ptr, len) }, last_sp)
}

/// 2-nibble 零假阳性表：对 `0x00..=0x7F` 精确匹配 `{0x09..=0x0D, '*', '<', '>', '[', '\\', ']', '_', '`'}`。
const PROSE_LO: [u8; 16] = [
    0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x03, 0x09, 0x0D, 0x09, 0x04, 0x08,
];
const PROSE_HI: [u8; 16] = [
    0x01, 0x00, 0x02, 0x04, 0x00, 0x08, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// 单遍判定纯文本段落是否同时满足 `escape(s) == s` 且 `squeeze(s) == s`（且不含 `\n`）。
#[inline]
pub(crate) fn is_clean_plain_prose(b: &[u8]) -> bool {
    if b.is_empty() {
        return true;
    }
    if b[0] == b' ' || b[b.len() - 1] == b' ' {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if b.len() >= 32 && (f & super::FEAT_AVX2) != 0 {
            // SAFETY: 已探测 AVX2。
            return unsafe { is_clean_plain_prose_avx2(b) };
        }
        if b.len() >= 16 && (f & super::FEAT_SSSE3) != 0 {
            // SAFETY: 已探测 SSSE3。
            return unsafe { is_clean_plain_prose_ssse3(b) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if b.len() >= 16 && (super::features() & super::FEAT_NEON) != 0 {
            // SAFETY: 已探测 NEON。
            return unsafe { is_clean_plain_prose_neon(b) };
        }
    }
    is_clean_plain_prose_scalar(b, false)
}

#[inline]
fn is_clean_plain_prose_scalar(b: &[u8], mut prev_sp: bool) -> bool {
    for &c in b {
        if c >= 0x80 || (PROSE_LO[(c & 0x0F) as usize] & PROSE_HI[(c >> 4) as usize]) != 0 {
            return false;
        }
        if c == b' ' {
            if prev_sp {
                return false;
            }
            prev_sp = true;
        } else {
            prev_sp = false;
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn is_clean_plain_prose_avx2(b: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let vlo = _mm256_broadcastsi128_si256(unsafe {
        _mm_loadu_si128(PROSE_LO.as_ptr() as *const __m128i)
    });
    let vhi = _mm256_broadcastsi128_si256(unsafe {
        _mm_loadu_si128(PROSE_HI.as_ptr() as *const __m128i)
    });
    let m0f = _mm256_set1_epi8(0x0F);
    let v_sp = _mm256_set1_epi8(b' ' as i8);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    let mut prev_sp = 0u32;
    while len >= 32 {
        // SAFETY: `len >= 32`。
        let v = unsafe { _mm256_loadu_si256(ptr as *const __m256i) };
        if _mm256_movemask_epi8(v) != 0 {
            return false;
        }
        let lo = _mm256_shuffle_epi8(vlo, _mm256_and_si256(v, m0f));
        let hi = _mm256_shuffle_epi8(vhi, _mm256_and_si256(_mm256_srli_epi16(v, 4), m0f));
        let hit = _mm256_and_si256(lo, hi);
        if _mm256_testz_si256(hit, hit) == 0 {
            return false;
        }
        let sp = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_sp)) as u32;
        if (sp & ((sp << 1) | prev_sp)) != 0 {
            return false;
        }
        prev_sp = sp >> 31;
        ptr = unsafe { ptr.add(32) };
        len -= 32;
    }
    // SAFETY: 剩余尾部有效。
    is_clean_plain_prose_scalar(
        unsafe { std::slice::from_raw_parts(ptr, len) },
        prev_sp != 0,
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn is_clean_plain_prose_ssse3(b: &[u8]) -> bool {
    use std::arch::x86_64::*;
    let vlo = unsafe { _mm_loadu_si128(PROSE_LO.as_ptr() as *const __m128i) };
    let vhi = unsafe { _mm_loadu_si128(PROSE_HI.as_ptr() as *const __m128i) };
    let m0f = _mm_set1_epi8(0x0F);
    let zero = _mm_setzero_si128();
    let v_sp = _mm_set1_epi8(b' ' as i8);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    let mut prev_sp = 0u32;
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        if _mm_movemask_epi8(v) != 0 {
            return false;
        }
        let lo = _mm_shuffle_epi8(vlo, _mm_and_si128(v, m0f));
        let hi = _mm_shuffle_epi8(vhi, _mm_and_si128(_mm_srli_epi16(v, 4), m0f));
        let hit = _mm_and_si128(lo, hi);
        if _mm_movemask_epi8(_mm_cmpeq_epi8(hit, zero)) != 0xFFFF {
            return false;
        }
        let sp = _mm_movemask_epi8(_mm_cmpeq_epi8(v, v_sp)) as u32;
        if (sp & ((sp << 1) | prev_sp)) != 0 {
            return false;
        }
        prev_sp = sp >> 15;
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    // SAFETY: 剩余尾部有效。
    is_clean_plain_prose_scalar(
        unsafe { std::slice::from_raw_parts(ptr, len) },
        prev_sp != 0,
    )
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn is_clean_plain_prose_neon(b: &[u8]) -> bool {
    use std::arch::aarch64::*;
    let vlo = unsafe { vld1q_u8(PROSE_LO.as_ptr()) };
    let vhi = unsafe { vld1q_u8(PROSE_HI.as_ptr()) };
    let m0f = vdupq_n_u8(0x0F);
    let v_sp = vdupq_n_u8(b' ');
    let mut prev_sp = vdupq_n_u8(0);
    let mut ptr = b.as_ptr();
    let mut len = b.len();
    while len >= 16 {
        // SAFETY: `len >= 16`。
        let v = unsafe { vld1q_u8(ptr) };
        if vmaxvq_u8(v) >= 0x80 {
            return false;
        }
        let lo = vqtbl1q_u8(vlo, vandq_u8(v, m0f));
        let hi = vqtbl1q_u8(vhi, vshrq_n_u8(v, 4));
        if vmaxvq_u8(vandq_u8(lo, hi)) != 0 {
            return false;
        }
        let sp = vceqq_u8(v, v_sp);
        let shifted = vextq_u8(prev_sp, sp, 15);
        if vmaxvq_u8(vandq_u8(sp, shifted)) != 0 {
            return false;
        }
        prev_sp = sp;
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }
    let last_sp = vgetq_lane_u8::<15>(prev_sp) != 0;
    // SAFETY: 剩余尾部有效。
    is_clean_plain_prose_scalar(unsafe { std::slice::from_raw_parts(ptr, len) }, last_sp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nibble_tables_have_zero_false_positives_across_all_256_bytes() {
        for b in 0u8..=255 {
            let md_want = matches!(b, b'\\' | b'`' | b'*' | b'_' | b'[' | b']' | b'<' | b'>');
            let cell_want = matches!(
                b,
                b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b'|' | 0xC2 | 0xE1 | 0xE2 | 0xE3
            );
            let rtf_want = matches!(b, b'{' | b'}' | b'\\' | b'\r' | b'\n');
            assert_eq!(find_md_escape(&[b]).is_some(), md_want, "md byte {b:#x}");
            assert_eq!(
                find_cell_special(&[b]).is_some(),
                cell_want,
                "cell byte {b:#x}"
            );
            assert_eq!(
                find_cell_or_escape(&[b]).is_some(),
                md_want || cell_want,
                "fused byte {b:#x}"
            );
            assert_eq!(find_rtf_delim(&[b]).is_some(), rtf_want, "rtf byte {b:#x}");
        }
    }

    #[test]
    fn simd_scanners_match_scalar_at_all_positions() {
        for len in 0..=130 {
            let mut buf = vec![b'A'; len];
            assert_eq!(find_md_escape(&buf), None);
            assert_eq!(find_cell_special(&buf), None);
            assert_eq!(find_cell_or_escape(&buf), None);
            assert_eq!(find_lt_or_amp(&buf), None);
            assert_eq!(find_tag_delim(&buf), None);
            assert_eq!(count_byte(&buf, b'\n'), 0);
            if len > 0 {
                let pos = (len * 7) % len;
                buf[pos] = b'*';
                assert_eq!(find_md_escape(&buf), Some(pos));
                assert_eq!(find_cell_or_escape(&buf), Some(pos));
                buf[pos] = b'|';
                assert_eq!(find_cell_special(&buf), Some(pos));
                assert_eq!(find_cell_or_escape(&buf), Some(pos));
                buf[pos] = b'&';
                assert_eq!(find_lt_or_amp(&buf), Some(pos));
                buf[pos] = b'\'';
                assert_eq!(find_tag_delim(&buf), Some(pos));
                buf[pos] = b'\n';
                assert_eq!(count_byte(&buf, b'\n'), 1);
            }
        }
        let mut chunk = [b'x'; 64];
        chunk[0] = b',';
        chunk[17] = b'"';
        chunk[31] = b'\r';
        chunk[32] = b'\n';
        chunk[63] = b',';
        let got = csv_masks_64(&chunk, b',');
        let want = csv_masks_64_scalar(&chunk, b',');
        assert_eq!(got, want);
        assert!(is_all_zero(&[0u8; 512]));
        let mut nz = [0u8; 512];
        nz[511] = 1;
        assert!(!is_all_zero(&nz));
    }

    #[test]
    fn clean_prose_and_squeezed_match_md_across_all_bytes_and_boundaries() {
        assert!(is_clean_squeezed(b""));
        assert!(is_clean_plain_prose(b""));
        for b in 0u8..=255 {
            let s = [b'a', b, b'z'];
            let ws_or_non_ascii = b >= 0x80 || (0x09..=0x0D).contains(&b);
            let md_esc = matches!(b, b'\\' | b'`' | b'*' | b'_' | b'[' | b']' | b'<' | b'>');
            assert_eq!(
                is_clean_squeezed(&s),
                !ws_or_non_ascii,
                "squeezed byte {b:#x}"
            );
            assert_eq!(
                is_clean_plain_prose(&s),
                !(ws_or_non_ascii || md_esc),
                "prose byte {b:#x}"
            );
        }
        // 跨越 16/32/64 字节边界的双空格、首尾空格、转义符检测
        for len in 2..=130 {
            let clean = vec![b'a'; len];
            assert!(is_clean_squeezed(&clean));
            assert!(is_clean_plain_prose(&clean));
            for pos in 0..len - 1 {
                let mut dbl = clean.clone();
                dbl[pos] = b' ';
                dbl[pos + 1] = b' ';
                assert!(!is_clean_squeezed(&dbl), "len={len} pos={pos}");
                assert!(!is_clean_plain_prose(&dbl), "len={len} pos={pos}");
            }
            let mut single = clean.clone();
            if len >= 3 {
                single[len / 2] = b' ';
                assert!(is_clean_squeezed(&single));
                assert!(is_clean_plain_prose(&single));
                // 确认与 md::squeeze / md::escape 完全恒等
                let st = std::str::from_utf8(&single).unwrap();
                assert_eq!(crate::md::squeeze(st), st);
                assert_eq!(crate::md::escape(st), st);
            }
            let mut lead = clean.clone();
            lead[0] = b' ';
            assert!(!is_clean_squeezed(&lead));
            assert!(!is_clean_plain_prose(&lead));
            let mut trail = clean;
            trail[len - 1] = b' ';
            assert!(!is_clean_squeezed(&trail));
            assert!(!is_clean_plain_prose(&trail));
        }
    }
}
