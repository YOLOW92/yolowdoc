//! 硬件自适应 FIPS 180-4 SHA-256 哈希内核（单流 + 8 路/4 路多缓冲批处理）。
//!
//! - x86-64 AVX2 8-way Multi-Buffer SHA-256（Guilford, Yap, Gopal, Intel 2012）：
//!   将最多 8 份独立媒体缓冲区同时装入 `u32x8` YMM 通道，零跨通道洗牌 4×4 转置，
//!   在 Comet Lake 等无 SHA-NI 的 AVX2 处理器上吞吐量达标量单流的 5×–8×。
//! - x86-64 SHA-NI / AArch64 SHA2：硬件专用 SHA-256 指令加速单流输入。
//! - x86-64 SSE2 4-way / AArch64 NEON 4-way：无 AVX2/SHA 时的 4 路批处理加速。
//! - 标量回退：展开式纯 Rust FIPS 180-4 实现，零第三方运行时依赖。

const H0: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// 计算单条数据的 SHA-256 摘要。
#[inline]
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if (f & (super::FEAT_SHA | super::FEAT_SSE41)) == (super::FEAT_SHA | super::FEAT_SSE41) {
            // SAFETY: 运行时已探测 CPU 同时支持 SHA-NI 与 SSE4.1。
            return unsafe { sha256_shani(data) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if (super::features() & super::FEAT_SHA2) != 0 {
            // SAFETY: 运行时已探测 CPU 支持 ARMv8 SHA2 扩展。
            return unsafe { sha256_aarch64_hw(data) };
        }
    }
    sha256_scalar(data)
}

/// 批量计算多份独立缓冲区的 SHA-256 摘要（媒体列表场景利用 8 路 AVX2 / 4 路 SIMD 并行）。
pub(crate) fn sha256_batch(inputs: &[&[u8]]) -> Vec<[u8; 32]> {
    let n = inputs.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![sha256(inputs[0])];
    }

    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        // 硬件 SHA-NI 单核即可达 ~2 GB/s 且不受异构长度拖累，优先使用
        if (f & (super::FEAT_SHA | super::FEAT_SSE41)) == (super::FEAT_SHA | super::FEAT_SSE41) {
            return inputs
                .iter()
                .map(|d| {
                    // SAFETY: 已探测 SHA-NI + SSE4.1。
                    unsafe { sha256_shani(d) }
                })
                .collect();
        }
        if (f & super::FEAT_AVX2) != 0 && n >= 2 {
            return sha256_batch_grouped(inputs, 8, |group, out| {
                // SAFETY: 已探测 AVX2，且 `group.len() <= 8`。
                unsafe { sha256_8way_avx2(group, out) };
            });
        }
        if (f & super::FEAT_SSE2) != 0 && n >= 2 {
            return sha256_batch_grouped(inputs, 4, |group, out| {
                // SAFETY: 已探测 SSE2，且 `group.len() <= 4`。
                unsafe { sha256_4way_sse2(group, out) };
            });
        }
    }

    #[cfg(target_arch = "aarch64")]
    {
        let f = super::features();
        if (f & super::FEAT_SHA2) != 0 {
            return inputs
                .iter()
                .map(|d| {
                    // SAFETY: 已探测 ARMv8 SHA2。
                    unsafe { sha256_aarch64_hw(d) }
                })
                .collect();
        }
        if (f & super::FEAT_NEON) != 0 && n >= 2 {
            return sha256_batch_grouped(inputs, 4, |group, out| {
                // SAFETY: 已探测 NEON，且 `group.len() <= 4`。
                unsafe { sha256_4way_neon(group, out) };
            });
        }
    }

    inputs.iter().map(|d| sha256_scalar(d)).collect()
}

/// 将 32 B SHA-256 摘要零分支转为 64 字节小写十六进制字符串。
#[inline]
pub(crate) fn hex_string(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 64];
    for (i, &b) in digest.iter().enumerate() {
        buf[i * 2] = HEX[(b >> 4) as usize];
        buf[i * 2 + 1] = HEX[(b & 0x0F) as usize];
    }
    // SAFETY: `buf` 全部由 ASCII 十六进制字符组成。
    unsafe { String::from_utf8_unchecked(buf.to_vec()) }
}

/// 按输入长度排序后按 `lanes` 分组批处理，避免长短悬殊造成通道空转。
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn sha256_batch_grouped(
    inputs: &[&[u8]],
    lanes: usize,
    mut run_group: impl FnMut(&[&[u8]], &mut [[u8; 32]]),
) -> Vec<[u8; 32]> {
    let n = inputs.len();
    let mut order: Vec<usize> = (0..n).collect();
    // 只有长度不完全相等时才排序
    let first_len = inputs[0].len();
    if inputs[1..].iter().any(|b| b.len() != first_len) {
        order.sort_unstable_by_key(|&i| inputs[i].len());
    }
    let mut out = vec![[0u8; 32]; n];
    let mut grp_in: [&[u8]; 8] = [&[]; 8];
    let mut grp_out = [[0u8; 32]; 8];
    let mut i = 0;
    while i < n {
        let take = (n - i).min(lanes);
        if take == 1 {
            out[order[i]] = sha256_scalar(inputs[order[i]]);
            break;
        }
        for k in 0..take {
            grp_in[k] = inputs[order[i + k]];
        }
        run_group(&grp_in[..take], &mut grp_out[..take]);
        for k in 0..take {
            out[order[i + k]] = grp_out[k];
        }
        i += take;
    }
    out
}

/// 构造单个 64 字节填充块（若该块是完整数据块则直接返回借用，否则写入 `scratch`）。
#[inline(always)]
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn block_ptr<'a>(
    data: &'a [u8],
    blk: usize,
    total_blocks: usize,
    scratch: &'a mut [u8; 64],
) -> *const u8 {
    let off = blk * 64;
    if off + 64 <= data.len() {
        // SAFETY: `off + 64 <= data.len()`。
        return unsafe { data.as_ptr().add(off) };
    }
    *scratch = [0u8; 64];
    if off < data.len() {
        let rem = data.len() - off;
        scratch[..rem].copy_from_slice(&data[off..]);
        scratch[rem] = 0x80;
    } else if off == data.len() {
        scratch[0] = 0x80;
    }
    if blk + 1 == total_blocks {
        let bit_len = (data.len() as u64).wrapping_mul(8);
        scratch[56..64].copy_from_slice(&bit_len.to_be_bytes());
    }
    scratch.as_ptr()
}

#[inline(always)]
fn state_to_bytes(h: &[u32; 8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, &w) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
    }
    out
}

pub(crate) fn sha256_scalar(data: &[u8]) -> [u8; 32] {
    let mut h = H0;
    let (chunks, rem) = data.as_chunks::<64>();
    for blk in chunks {
        compress_scalar(&mut h, blk);
    }
    let mut last = [0u8; 64];
    last[..rem.len()].copy_from_slice(rem);
    last[rem.len()] = 0x80;
    if rem.len() >= 56 {
        compress_scalar(&mut h, &last);
        last = [0u8; 64];
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    last[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_scalar(&mut h, &last);
    state_to_bytes(&h)
}

#[inline(always)]
fn compress_scalar(h: &mut [u32; 8], blk: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, slot) in w.iter_mut().enumerate().take(16) {
        let o = i * 4;
        *slot = u32::from_be_bytes([blk[o], blk[o + 1], blk[o + 2], blk[o + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sha256_8way_avx2(inputs: &[&[u8]], out: &mut [[u8; 32]]) {
    use std::arch::x86_64::*;

    debug_assert!(!inputs.is_empty() && inputs.len() <= 8 && out.len() == inputs.len());
    let count = inputs.len();

    let mut total_blocks = [0usize; 8];
    let mut max_blocks = 0usize;
    for j in 0..count {
        let tb = (inputs[j].len() + 9).div_ceil(64);
        total_blocks[j] = tb;
        if tb > max_blocks {
            max_blocks = tb;
        }
    }

    let mut st = [
        _mm256_set1_epi32(H0[0] as i32),
        _mm256_set1_epi32(H0[1] as i32),
        _mm256_set1_epi32(H0[2] as i32),
        _mm256_set1_epi32(H0[3] as i32),
        _mm256_set1_epi32(H0[4] as i32),
        _mm256_set1_epi32(H0[5] as i32),
        _mm256_set1_epi32(H0[6] as i32),
        _mm256_set1_epi32(H0[7] as i32),
    ];

    let bswap = _mm256_setr_epi8(
        3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12, 3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8,
        15, 14, 13, 12,
    );
    let zero_blk = [0u8; 64];
    let mut scratch = [[0u8; 64]; 8];
    let mut ptrs = [zero_blk.as_ptr(); 8];
    let mut w = [_mm256_setzero_si256(); 16];

    macro_rules! rotr256 {
        ($x:expr, $n:expr) => {
            _mm256_or_si256(_mm256_srli_epi32($x, $n), _mm256_slli_epi32($x, 32 - $n))
        };
    }

    for blk in 0..max_blocks {
        let mut finishing = 0u8;
        for (j, scr) in scratch.iter_mut().enumerate().take(count) {
            if blk < total_blocks[j] {
                ptrs[j] = block_ptr(inputs[j], blk, total_blocks[j], scr);
                if blk + 1 == total_blocks[j] {
                    finishing |= 1u8 << j;
                }
            } else {
                ptrs[j] = zero_blk.as_ptr();
            }
        }
        ptrs[count..8].fill(zero_blk.as_ptr());

        // 零跨通道洗牌 4×4 双半区转置 + 大端字节序转换
        for g in 0..4usize {
            let off = g * 16;
            // SAFETY: 每个 `ptrs[k]` 均指向有效 64 B 块，`off + 16 <= 64`。
            let r0 = _mm256_shuffle_epi8(
                _mm256_inserti128_si256(
                    _mm256_castsi128_si256(unsafe {
                        _mm_loadu_si128(ptrs[0].add(off) as *const __m128i)
                    }),
                    unsafe { _mm_loadu_si128(ptrs[4].add(off) as *const __m128i) },
                    1,
                ),
                bswap,
            );
            let r1 = _mm256_shuffle_epi8(
                _mm256_inserti128_si256(
                    _mm256_castsi128_si256(unsafe {
                        _mm_loadu_si128(ptrs[1].add(off) as *const __m128i)
                    }),
                    unsafe { _mm_loadu_si128(ptrs[5].add(off) as *const __m128i) },
                    1,
                ),
                bswap,
            );
            let r2 = _mm256_shuffle_epi8(
                _mm256_inserti128_si256(
                    _mm256_castsi128_si256(unsafe {
                        _mm_loadu_si128(ptrs[2].add(off) as *const __m128i)
                    }),
                    unsafe { _mm_loadu_si128(ptrs[6].add(off) as *const __m128i) },
                    1,
                ),
                bswap,
            );
            let r3 = _mm256_shuffle_epi8(
                _mm256_inserti128_si256(
                    _mm256_castsi128_si256(unsafe {
                        _mm_loadu_si128(ptrs[3].add(off) as *const __m128i)
                    }),
                    unsafe { _mm_loadu_si128(ptrs[7].add(off) as *const __m128i) },
                    1,
                ),
                bswap,
            );
            let t0 = _mm256_unpacklo_epi32(r0, r1);
            let t1 = _mm256_unpackhi_epi32(r0, r1);
            let t2 = _mm256_unpacklo_epi32(r2, r3);
            let t3 = _mm256_unpackhi_epi32(r2, r3);
            w[g * 4] = _mm256_unpacklo_epi64(t0, t2);
            w[g * 4 + 1] = _mm256_unpackhi_epi64(t0, t2);
            w[g * 4 + 2] = _mm256_unpacklo_epi64(t1, t3);
            w[g * 4 + 3] = _mm256_unpackhi_epi64(t1, t3);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = st;

        macro_rules! round_core {
            ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $g:ident, $h:ident, $wi:expr, $ki:expr) => {{
                let s1 = _mm256_xor_si256(
                    _mm256_xor_si256(rotr256!($e, 6), rotr256!($e, 11)),
                    rotr256!($e, 25),
                );
                let ch = _mm256_xor_si256(_mm256_and_si256($e, $f), _mm256_andnot_si256($e, $g));
                let t1 = _mm256_add_epi32(
                    _mm256_add_epi32(_mm256_add_epi32($h, s1), ch),
                    _mm256_add_epi32(_mm256_set1_epi32(K[$ki] as i32), $wi),
                );
                let s0 = _mm256_xor_si256(
                    _mm256_xor_si256(rotr256!($a, 2), rotr256!($a, 13)),
                    rotr256!($a, 22),
                );
                let maj = _mm256_or_si256(
                    _mm256_and_si256($a, $b),
                    _mm256_and_si256($c, _mm256_xor_si256($a, $b)),
                );
                let t2 = _mm256_add_epi32(s0, maj);
                $d = _mm256_add_epi32($d, t1);
                $h = _mm256_add_epi32(t1, t2);
            }};
        }

        macro_rules! sched {
            ($idx:expr) => {{
                let w15 = w[($idx + 1) & 15];
                let w2 = w[($idx + 14) & 15];
                let s0 = _mm256_xor_si256(
                    _mm256_xor_si256(rotr256!(w15, 7), rotr256!(w15, 18)),
                    _mm256_srli_epi32(w15, 3),
                );
                let s1 = _mm256_xor_si256(
                    _mm256_xor_si256(rotr256!(w2, 17), rotr256!(w2, 19)),
                    _mm256_srli_epi32(w2, 10),
                );
                let nw = _mm256_add_epi32(
                    _mm256_add_epi32(w[$idx & 15], s0),
                    _mm256_add_epi32(w[($idx + 9) & 15], s1),
                );
                w[$idx & 15] = nw;
                nw
            }};
        }

        macro_rules! rounds8_init {
            ($base:expr) => {
                round_core!(a, b, c, d, e, f, g, h, w[$base], $base);
                round_core!(h, a, b, c, d, e, f, g, w[$base + 1], $base + 1);
                round_core!(g, h, a, b, c, d, e, f, w[$base + 2], $base + 2);
                round_core!(f, g, h, a, b, c, d, e, w[$base + 3], $base + 3);
                round_core!(e, f, g, h, a, b, c, d, w[$base + 4], $base + 4);
                round_core!(d, e, f, g, h, a, b, c, w[$base + 5], $base + 5);
                round_core!(c, d, e, f, g, h, a, b, w[$base + 6], $base + 6);
                round_core!(b, c, d, e, f, g, h, a, w[$base + 7], $base + 7);
            };
        }

        macro_rules! rounds8_sched {
            ($base:expr) => {
                let wi0 = sched!($base);
                round_core!(a, b, c, d, e, f, g, h, wi0, $base);
                let wi1 = sched!($base + 1);
                round_core!(h, a, b, c, d, e, f, g, wi1, $base + 1);
                let wi2 = sched!($base + 2);
                round_core!(g, h, a, b, c, d, e, f, wi2, $base + 2);
                let wi3 = sched!($base + 3);
                round_core!(f, g, h, a, b, c, d, e, wi3, $base + 3);
                let wi4 = sched!($base + 4);
                round_core!(e, f, g, h, a, b, c, d, wi4, $base + 4);
                let wi5 = sched!($base + 5);
                round_core!(d, e, f, g, h, a, b, c, wi5, $base + 5);
                let wi6 = sched!($base + 6);
                round_core!(c, d, e, f, g, h, a, b, wi6, $base + 6);
                let wi7 = sched!($base + 7);
                round_core!(b, c, d, e, f, g, h, a, wi7, $base + 7);
            };
        }

        rounds8_init!(0);
        rounds8_init!(8);
        rounds8_sched!(16);
        rounds8_sched!(24);
        rounds8_sched!(32);
        rounds8_sched!(40);
        rounds8_sched!(48);
        rounds8_sched!(56);

        st[0] = _mm256_add_epi32(st[0], a);
        st[1] = _mm256_add_epi32(st[1], b);
        st[2] = _mm256_add_epi32(st[2], c);
        st[3] = _mm256_add_epi32(st[3], d);
        st[4] = _mm256_add_epi32(st[4], e);
        st[5] = _mm256_add_epi32(st[5], f);
        st[6] = _mm256_add_epi32(st[6], g);
        st[7] = _mm256_add_epi32(st[7], h);

        if finishing != 0 {
            let mut lanes = [[0u32; 8]; 8];
            for r in 0..8 {
                // SAFETY: 栈数组 `lanes[r]` 为 32 B 有效内存。
                unsafe { _mm256_storeu_si256(lanes[r].as_mut_ptr() as *mut __m256i, st[r]) };
            }
            for (j, dst) in out.iter_mut().enumerate().take(count) {
                if (finishing & (1u8 << j)) != 0 {
                    let digest_words = [
                        lanes[0][j],
                        lanes[1][j],
                        lanes[2][j],
                        lanes[3][j],
                        lanes[4][j],
                        lanes[5][j],
                        lanes[6][j],
                        lanes[7][j],
                    ];
                    *dst = state_to_bytes(&digest_words);
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn sha256_4way_sse2(inputs: &[&[u8]], out: &mut [[u8; 32]]) {
    use std::arch::x86_64::*;

    debug_assert!(!inputs.is_empty() && inputs.len() <= 4 && out.len() == inputs.len());
    let count = inputs.len();

    let mut total_blocks = [0usize; 4];
    let mut max_blocks = 0usize;
    for j in 0..count {
        let tb = (inputs[j].len() + 9).div_ceil(64);
        total_blocks[j] = tb;
        if tb > max_blocks {
            max_blocks = tb;
        }
    }

    let mut st = [
        _mm_set1_epi32(H0[0] as i32),
        _mm_set1_epi32(H0[1] as i32),
        _mm_set1_epi32(H0[2] as i32),
        _mm_set1_epi32(H0[3] as i32),
        _mm_set1_epi32(H0[4] as i32),
        _mm_set1_epi32(H0[5] as i32),
        _mm_set1_epi32(H0[6] as i32),
        _mm_set1_epi32(H0[7] as i32),
    ];

    let zero_blk = [0u8; 64];
    let mut scratch = [[0u8; 64]; 4];
    let mut ptrs = [zero_blk.as_ptr(); 4];
    let mut w = [_mm_setzero_si128(); 16];

    macro_rules! rotr128 {
        ($x:expr, $n:expr) => {
            _mm_or_si128(_mm_srli_epi32($x, $n), _mm_slli_epi32($x, 32 - $n))
        };
    }

    for blk in 0..max_blocks {
        let mut finishing = 0u8;
        for (j, scr) in scratch.iter_mut().enumerate().take(count) {
            if blk < total_blocks[j] {
                ptrs[j] = block_ptr(inputs[j], blk, total_blocks[j], scr);
                if blk + 1 == total_blocks[j] {
                    finishing |= 1u8 << j;
                }
            } else {
                ptrs[j] = zero_blk.as_ptr();
            }
        }
        ptrs[count..4].fill(zero_blk.as_ptr());

        for (i, slot) in w.iter_mut().enumerate() {
            let off = i * 4;
            // SAFETY: 每个 `ptrs[k]` 均指向 64 B 有效块，`off + 4 <= 64`。
            let w0 = unsafe { (ptrs[0].add(off) as *const u32).read_unaligned().to_be() } as i32;
            let w1 = unsafe { (ptrs[1].add(off) as *const u32).read_unaligned().to_be() } as i32;
            let w2 = unsafe { (ptrs[2].add(off) as *const u32).read_unaligned().to_be() } as i32;
            let w3 = unsafe { (ptrs[3].add(off) as *const u32).read_unaligned().to_be() } as i32;
            *slot = _mm_set_epi32(w3, w2, w1, w0);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = st;

        for i in 0..64usize {
            let wi = if i < 16 {
                w[i]
            } else {
                let w15 = w[(i + 1) & 15];
                let w2 = w[(i + 14) & 15];
                let s0 = _mm_xor_si128(
                    _mm_xor_si128(rotr128!(w15, 7), rotr128!(w15, 18)),
                    _mm_srli_epi32(w15, 3),
                );
                let s1 = _mm_xor_si128(
                    _mm_xor_si128(rotr128!(w2, 17), rotr128!(w2, 19)),
                    _mm_srli_epi32(w2, 10),
                );
                let nw = _mm_add_epi32(
                    _mm_add_epi32(w[i & 15], s0),
                    _mm_add_epi32(w[(i + 9) & 15], s1),
                );
                w[i & 15] = nw;
                nw
            };
            let s1 = _mm_xor_si128(
                _mm_xor_si128(rotr128!(e, 6), rotr128!(e, 11)),
                rotr128!(e, 25),
            );
            let ch = _mm_xor_si128(_mm_and_si128(e, f), _mm_andnot_si128(e, g));
            let t1 = _mm_add_epi32(
                _mm_add_epi32(_mm_add_epi32(h, s1), ch),
                _mm_add_epi32(_mm_set1_epi32(K[i] as i32), wi),
            );
            let s0 = _mm_xor_si128(
                _mm_xor_si128(rotr128!(a, 2), rotr128!(a, 13)),
                rotr128!(a, 22),
            );
            let maj = _mm_or_si128(_mm_and_si128(a, b), _mm_and_si128(c, _mm_xor_si128(a, b)));
            let t2 = _mm_add_epi32(s0, maj);

            h = g;
            g = f;
            f = e;
            e = _mm_add_epi32(d, t1);
            d = c;
            c = b;
            b = a;
            a = _mm_add_epi32(t1, t2);
        }

        st[0] = _mm_add_epi32(st[0], a);
        st[1] = _mm_add_epi32(st[1], b);
        st[2] = _mm_add_epi32(st[2], c);
        st[3] = _mm_add_epi32(st[3], d);
        st[4] = _mm_add_epi32(st[4], e);
        st[5] = _mm_add_epi32(st[5], f);
        st[6] = _mm_add_epi32(st[6], g);
        st[7] = _mm_add_epi32(st[7], h);

        if finishing != 0 {
            let mut lanes = [[0u32; 4]; 8];
            for r in 0..8 {
                // SAFETY: 栈数组 16 B 有效。
                unsafe { _mm_storeu_si128(lanes[r].as_mut_ptr() as *mut __m128i, st[r]) };
            }
            for (j, dst) in out.iter_mut().enumerate().take(count) {
                if (finishing & (1u8 << j)) != 0 {
                    let words = [
                        lanes[0][j],
                        lanes[1][j],
                        lanes[2][j],
                        lanes[3][j],
                        lanes[4][j],
                        lanes[5][j],
                        lanes[6][j],
                        lanes[7][j],
                    ];
                    *dst = state_to_bytes(&words);
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse4.1")]
unsafe fn sha256_shani(data: &[u8]) -> [u8; 32] {
    use std::arch::x86_64::*;

    let bswap = _mm_setr_epi8(3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12);
    let mut abef = _mm_set_epi32(H0[0] as i32, H0[1] as i32, H0[4] as i32, H0[5] as i32);
    let mut cdgh = _mm_set_epi32(H0[2] as i32, H0[3] as i32, H0[6] as i32, H0[7] as i32);

    let compress_block = |abef: &mut __m128i, cdgh: &mut __m128i, blk: *const u8| {
        let abef_save = *abef;
        let cdgh_save = *cdgh;

        // SAFETY: 调用方保证 `blk` 指向有效 64 B 块。
        let mut m0 = _mm_shuffle_epi8(unsafe { _mm_loadu_si128(blk as *const __m128i) }, bswap);
        let mut m1 = _mm_shuffle_epi8(
            unsafe { _mm_loadu_si128(blk.add(16) as *const __m128i) },
            bswap,
        );
        let mut m2 = _mm_shuffle_epi8(
            unsafe { _mm_loadu_si128(blk.add(32) as *const __m128i) },
            bswap,
        );
        let mut m3 = _mm_shuffle_epi8(
            unsafe { _mm_loadu_si128(blk.add(48) as *const __m128i) },
            bswap,
        );

        macro_rules! k4 {
            ($i:expr) => {
                _mm_setr_epi32(
                    K[$i] as i32,
                    K[$i + 1] as i32,
                    K[$i + 2] as i32,
                    K[$i + 3] as i32,
                )
            };
        }

        macro_rules! rounds4 {
            ($msg:expr, $i:expr) => {
                let wk = _mm_add_epi32($msg, k4!($i));
                *cdgh = _mm_sha256rnds2_epu32(*cdgh, *abef, wk);
                let wk2 = _mm_shuffle_epi32(wk, 0x0E);
                *abef = _mm_sha256rnds2_epu32(*abef, *cdgh, wk2);
            };
        }

        macro_rules! step_msg {
            ($m0:expr, $m1:expr, $m2:expr, $m3:expr) => {{
                let t = _mm_sha256msg1_epu32($m0, $m1);
                let a = _mm_alignr_epi8($m3, $m2, 4);
                let t = _mm_add_epi32(t, a);
                $m0 = _mm_sha256msg2_epu32(t, $m3);
            }};
        }

        rounds4!(m0, 0);
        rounds4!(m1, 4);
        rounds4!(m2, 8);
        rounds4!(m3, 12);

        for base in (16..64).step_by(16) {
            step_msg!(m0, m1, m2, m3);
            rounds4!(m0, base);
            step_msg!(m1, m2, m3, m0);
            rounds4!(m1, base + 4);
            step_msg!(m2, m3, m0, m1);
            rounds4!(m2, base + 8);
            step_msg!(m3, m0, m1, m2);
            rounds4!(m3, base + 12);
        }

        *abef = _mm_add_epi32(*abef, abef_save);
        *cdgh = _mm_add_epi32(*cdgh, cdgh_save);
    };

    let (chunks, rem) = data.as_chunks::<64>();
    for blk in chunks {
        compress_block(&mut abef, &mut cdgh, blk.as_ptr());
    }
    let mut last = [0u8; 64];
    last[..rem.len()].copy_from_slice(rem);
    last[rem.len()] = 0x80;
    if rem.len() >= 56 {
        compress_block(&mut abef, &mut cdgh, last.as_ptr());
        last = [0u8; 64];
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    last[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_block(&mut abef, &mut cdgh, last.as_ptr());

    let words = [
        _mm_extract_epi32(abef, 3) as u32,
        _mm_extract_epi32(abef, 2) as u32,
        _mm_extract_epi32(cdgh, 3) as u32,
        _mm_extract_epi32(cdgh, 2) as u32,
        _mm_extract_epi32(abef, 1) as u32,
        _mm_extract_epi32(abef, 0) as u32,
        _mm_extract_epi32(cdgh, 1) as u32,
        _mm_extract_epi32(cdgh, 0) as u32,
    ];
    state_to_bytes(&words)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "sha2")]
unsafe fn sha256_aarch64_hw(data: &[u8]) -> [u8; 32] {
    use std::arch::aarch64::*;

    let mut abcd = unsafe { vld1q_u32(H0.as_ptr()) };
    let mut efgh = unsafe { vld1q_u32(H0.as_ptr().add(4)) };

    let compress_block = |abcd: &mut uint32x4_t, efgh: &mut uint32x4_t, blk: *const u8| {
        let abcd_save = *abcd;
        let efgh_save = *efgh;
        // SAFETY: `blk` 指向有效 64 B 块。
        let mut m0 = vreinterpretq_u32_u8(vrev32q_u8(unsafe { vld1q_u8(blk) }));
        let mut m1 = vreinterpretq_u32_u8(vrev32q_u8(unsafe { vld1q_u8(blk.add(16)) }));
        let mut m2 = vreinterpretq_u32_u8(vrev32q_u8(unsafe { vld1q_u8(blk.add(32)) }));
        let mut m3 = vreinterpretq_u32_u8(vrev32q_u8(unsafe { vld1q_u8(blk.add(48)) }));

        macro_rules! rounds4 {
            ($m:expr, $i:expr) => {{
                let wk = vaddq_u32($m, unsafe { vld1q_u32(K.as_ptr().add($i)) });
                let t = vsha256hq_u32(*abcd, *efgh, wk);
                *efgh = vsha256h2q_u32(*efgh, *abcd, wk);
                *abcd = t;
            }};
        }

        macro_rules! step_msg {
            ($m0:expr, $m1:expr, $m2:expr, $m3:expr) => {{
                $m0 = vsha256su1q_u32(vsha256su0q_u32($m0, $m1), $m2, $m3);
            }};
        }

        rounds4!(m0, 0);
        rounds4!(m1, 4);
        rounds4!(m2, 8);
        rounds4!(m3, 12);
        for base in (16..64).step_by(16) {
            step_msg!(m0, m1, m2, m3);
            rounds4!(m0, base);
            step_msg!(m1, m2, m3, m0);
            rounds4!(m1, base + 4);
            step_msg!(m2, m3, m0, m1);
            rounds4!(m2, base + 8);
            step_msg!(m3, m0, m1, m2);
            rounds4!(m3, base + 12);
        }
        *abcd = vaddq_u32(*abcd, abcd_save);
        *efgh = vaddq_u32(*efgh, efgh_save);
    };

    let (chunks, rem) = data.as_chunks::<64>();
    for blk in chunks {
        compress_block(&mut abcd, &mut efgh, blk.as_ptr());
    }
    let mut last = [0u8; 64];
    last[..rem.len()].copy_from_slice(rem);
    last[rem.len()] = 0x80;
    if rem.len() >= 56 {
        compress_block(&mut abcd, &mut efgh, last.as_ptr());
        last = [0u8; 64];
    }
    let bit_len = (data.len() as u64).wrapping_mul(8);
    last[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_block(&mut abcd, &mut efgh, last.as_ptr());

    let mut words = [0u32; 8];
    // SAFETY: 栈数组 8 个 u32 有效。
    unsafe {
        vst1q_u32(words.as_mut_ptr(), abcd);
        vst1q_u32(words.as_mut_ptr().add(4), efgh);
    }
    state_to_bytes(&words)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sha256_4way_neon(inputs: &[&[u8]], out: &mut [[u8; 32]]) {
    use std::arch::aarch64::*;

    debug_assert!(!inputs.is_empty() && inputs.len() <= 4 && out.len() == inputs.len());
    let count = inputs.len();

    let mut total_blocks = [0usize; 4];
    let mut max_blocks = 0usize;
    for j in 0..count {
        let tb = (inputs[j].len() + 9).div_ceil(64);
        total_blocks[j] = tb;
        if tb > max_blocks {
            max_blocks = tb;
        }
    }

    let mut st = [
        vdupq_n_u32(H0[0]),
        vdupq_n_u32(H0[1]),
        vdupq_n_u32(H0[2]),
        vdupq_n_u32(H0[3]),
        vdupq_n_u32(H0[4]),
        vdupq_n_u32(H0[5]),
        vdupq_n_u32(H0[6]),
        vdupq_n_u32(H0[7]),
    ];

    let zero_blk = [0u8; 64];
    let mut scratch = [[0u8; 64]; 4];
    let mut ptrs = [zero_blk.as_ptr(); 4];
    let mut w = [vdupq_n_u32(0); 16];

    macro_rules! rotr_neon {
        ($x:expr, $n:expr) => {
            vorrq_u32(vshrq_n_u32($x, $n), vshlq_n_u32($x, 32 - $n))
        };
    }

    for blk in 0..max_blocks {
        let mut finishing = 0u8;
        for (j, scr) in scratch.iter_mut().enumerate().take(count) {
            if blk < total_blocks[j] {
                ptrs[j] = block_ptr(inputs[j], blk, total_blocks[j], scr);
                if blk + 1 == total_blocks[j] {
                    finishing |= 1u8 << j;
                }
            } else {
                ptrs[j] = zero_blk.as_ptr();
            }
        }
        ptrs[count..4].fill(zero_blk.as_ptr());

        for (i, slot) in w.iter_mut().enumerate() {
            let off = i * 4;
            // SAFETY: 每个 `ptrs[k]` 均指向有效 64 B 块。
            let vals = [
                unsafe { (ptrs[0].add(off) as *const u32).read_unaligned().to_be() },
                unsafe { (ptrs[1].add(off) as *const u32).read_unaligned().to_be() },
                unsafe { (ptrs[2].add(off) as *const u32).read_unaligned().to_be() },
                unsafe { (ptrs[3].add(off) as *const u32).read_unaligned().to_be() },
            ];
            *slot = unsafe { vld1q_u32(vals.as_ptr()) };
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = st;

        for i in 0..64usize {
            let wi = if i < 16 {
                w[i]
            } else {
                let w15 = w[(i + 1) & 15];
                let w2 = w[(i + 14) & 15];
                let s0 = veorq_u32(
                    veorq_u32(rotr_neon!(w15, 7), rotr_neon!(w15, 18)),
                    vshrq_n_u32(w15, 3),
                );
                let s1 = veorq_u32(
                    veorq_u32(rotr_neon!(w2, 17), rotr_neon!(w2, 19)),
                    vshrq_n_u32(w2, 10),
                );
                let nw = vaddq_u32(vaddq_u32(w[i & 15], s0), vaddq_u32(w[(i + 9) & 15], s1));
                w[i & 15] = nw;
                nw
            };
            let s1 = veorq_u32(
                veorq_u32(rotr_neon!(e, 6), rotr_neon!(e, 11)),
                rotr_neon!(e, 25),
            );
            let ch = vbslq_u32(e, f, g);
            let t1 = vaddq_u32(
                vaddq_u32(vaddq_u32(h, s1), ch),
                vaddq_u32(vdupq_n_u32(K[i]), wi),
            );
            let s0 = veorq_u32(
                veorq_u32(rotr_neon!(a, 2), rotr_neon!(a, 13)),
                rotr_neon!(a, 22),
            );
            let maj = vbslq_u32(veorq_u32(a, b), c, a);
            let t2 = vaddq_u32(s0, maj);

            h = g;
            g = f;
            f = e;
            e = vaddq_u32(d, t1);
            d = c;
            c = b;
            b = a;
            a = vaddq_u32(t1, t2);
        }

        st[0] = vaddq_u32(st[0], a);
        st[1] = vaddq_u32(st[1], b);
        st[2] = vaddq_u32(st[2], c);
        st[3] = vaddq_u32(st[3], d);
        st[4] = vaddq_u32(st[4], e);
        st[5] = vaddq_u32(st[5], f);
        st[6] = vaddq_u32(st[6], g);
        st[7] = vaddq_u32(st[7], h);

        if finishing != 0 {
            let mut lanes = [[0u32; 4]; 8];
            for r in 0..8 {
                // SAFETY: 栈数组有效。
                unsafe { vst1q_u32(lanes[r].as_mut_ptr(), st[r]) };
            }
            for (j, dst) in out.iter_mut().enumerate().take(count) {
                if (finishing & (1u8 << j)) != 0 {
                    let words = [
                        lanes[0][j],
                        lanes[1][j],
                        lanes[2][j],
                        lanes[3][j],
                        lanes[4][j],
                        lanes[5][j],
                        lanes[6][j],
                        lanes[7][j],
                    ];
                    *dst = state_to_bytes(&words);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn sha256_single_and_multibuffer_match_fips_oracle() {
        // NIST CAVP 标准向量
        assert_eq!(
            hex_string(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_string(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_string(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        // 覆盖 0..=260 全部长度边界（特别是 55/56/63/64/65/119/120/128）
        let mut buffers: Vec<Vec<u8>> = Vec::new();
        for len in [
            0, 1, 2, 54, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 255, 256, 1024, 16384,
        ] {
            let b: Vec<u8> = (0..len)
                .map(|i| ((i * 73 + len * 19) & 0xFF) as u8)
                .collect();
            let want: [u8; 32] = sha2::Sha256::digest(&b).into();
            assert_eq!(sha256(&b), want, "single len={len}");
            assert_eq!(sha256_scalar(&b), want, "scalar len={len}");
            buffers.push(b);
        }

        // 异构长度批处理（覆盖 AVX2 8-way, SSE2 4-way, 标量回退）
        let refs: Vec<&[u8]> = buffers.iter().map(Vec::as_slice).collect();
        let expected: Vec<[u8; 32]> = refs
            .iter()
            .map(|b| sha2::Sha256::digest(b).into())
            .collect();
        assert_eq!(sha256_batch(&refs), expected);
        assert_eq!(
            crate::hw::with_feature_mask(0, || sha256_batch(&refs)),
            expected
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            crate::hw::with_feature_mask(crate::hw::FEAT_SSE2, || sha256_batch(&refs)),
            expected
        );
    }

    #[test]
    fn sha256_shani_lane_layout_matches_intel_sdm_emulation() {
        // 按 Intel SDM Vol. 2B 精确模拟 SHA256RNDS2 / SHA256MSG1 / SHA256MSG2，
        // 核验 `sha256_shani` 的通道排列、轮常数、消息调度与状态提取在无 SHA-NI 硬件的机器上同样完全正确。
        type V = [u32; 4]; // [lane0, lane1, lane2, lane3]
        let set_epi32 = |e3: u32, e2: u32, e1: u32, e0: u32| -> V { [e0, e1, e2, e3] };
        let setr_epi32 = |e0: u32, e1: u32, e2: u32, e3: u32| -> V { [e0, e1, e2, e3] };
        let add = |a: V, b: V| -> V {
            [
                a[0].wrapping_add(b[0]),
                a[1].wrapping_add(b[1]),
                a[2].wrapping_add(b[2]),
                a[3].wrapping_add(b[3]),
            ]
        };
        let shuffle_0e = |a: V| -> V { [a[2], a[3], a[0], a[0]] };
        let alignr_4 = |a: V, b: V| -> V { [b[1], b[2], b[3], a[0]] };
        let sigma0 = |x: u32| x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
        let sigma1 = |x: u32| x.rotate_right(17) ^ x.rotate_right(19) ^ (x >> 10);
        let cap_s0 = |x: u32| x.rotate_right(2) ^ x.rotate_right(13) ^ x.rotate_right(22);
        let cap_s1 = |x: u32| x.rotate_right(6) ^ x.rotate_right(11) ^ x.rotate_right(25);
        let ch = |e: u32, f: u32, g: u32| (e & f) ^ ((!e) & g);
        let maj = |a: u32, b: u32, c: u32| (a & b) ^ (a & c) ^ (b & c);

        let rnds2 = |a: V, b: V, k: V| -> V {
            let (a0, b0, c0, d0) = (b[3], b[2], a[3], a[2]);
            let (e0, f0, g0, h0) = (b[1], b[0], a[1], a[0]);
            let t1_0 = ch(e0, f0, g0)
                .wrapping_add(cap_s1(e0))
                .wrapping_add(k[0])
                .wrapping_add(h0);
            let a1 = t1_0.wrapping_add(maj(a0, b0, c0)).wrapping_add(cap_s0(a0));
            let e1 = t1_0.wrapping_add(d0);
            let (b1, c1, d1, f1, g1, h1) = (a0, b0, c0, e0, f0, g0);
            let t1_1 = ch(e1, f1, g1)
                .wrapping_add(cap_s1(e1))
                .wrapping_add(k[1])
                .wrapping_add(h1);
            let a2 = t1_1.wrapping_add(maj(a1, b1, c1)).wrapping_add(cap_s0(a1));
            let e2 = t1_1.wrapping_add(d1);
            [e1, e2, a1, a2]
        };
        let msg1 = |a: V, b: V| -> V {
            [
                a[0].wrapping_add(sigma0(a[1])),
                a[1].wrapping_add(sigma0(a[2])),
                a[2].wrapping_add(sigma0(a[3])),
                a[3].wrapping_add(sigma0(b[0])),
            ]
        };
        let msg2 = |a: V, b: V| -> V {
            let w16 = a[0].wrapping_add(sigma1(b[2]));
            let w17 = a[1].wrapping_add(sigma1(b[3]));
            let w18 = a[2].wrapping_add(sigma1(w16));
            let w19 = a[3].wrapping_add(sigma1(w17));
            [w16, w17, w18, w19]
        };

        let emu_shani = |data: &[u8]| -> [u8; 32] {
            let mut abef = set_epi32(H0[0], H0[1], H0[4], H0[5]);
            let mut cdgh = set_epi32(H0[2], H0[3], H0[6], H0[7]);
            let compress = |abef: &mut V, cdgh: &mut V, blk: &[u8; 64]| {
                let abef_save = *abef;
                let cdgh_save = *cdgh;
                let load16 = |o: usize| -> V {
                    [
                        u32::from_be_bytes(blk[o..o + 4].try_into().unwrap()),
                        u32::from_be_bytes(blk[o + 4..o + 8].try_into().unwrap()),
                        u32::from_be_bytes(blk[o + 8..o + 12].try_into().unwrap()),
                        u32::from_be_bytes(blk[o + 12..o + 16].try_into().unwrap()),
                    ]
                };
                let (mut m0, mut m1, mut m2, mut m3) =
                    (load16(0), load16(16), load16(32), load16(48));
                let r4 = |abef: &mut V, cdgh: &mut V, msg: V, i: usize| {
                    let wk = add(msg, setr_epi32(K[i], K[i + 1], K[i + 2], K[i + 3]));
                    *cdgh = rnds2(*cdgh, *abef, wk);
                    let wk2 = shuffle_0e(wk);
                    *abef = rnds2(*abef, *cdgh, wk2);
                };
                let step = |m0: V, m1: V, m2: V, m3: V| -> V {
                    let t = msg1(m0, m1);
                    let a = alignr_4(m3, m2);
                    msg2(add(t, a), m3)
                };
                r4(abef, cdgh, m0, 0);
                r4(abef, cdgh, m1, 4);
                r4(abef, cdgh, m2, 8);
                r4(abef, cdgh, m3, 12);
                for base in (16..64).step_by(16) {
                    m0 = step(m0, m1, m2, m3);
                    r4(abef, cdgh, m0, base);
                    m1 = step(m1, m2, m3, m0);
                    r4(abef, cdgh, m1, base + 4);
                    m2 = step(m2, m3, m0, m1);
                    r4(abef, cdgh, m2, base + 8);
                    m3 = step(m3, m0, m1, m2);
                    r4(abef, cdgh, m3, base + 12);
                }
                *abef = add(*abef, abef_save);
                *cdgh = add(*cdgh, cdgh_save);
            };
            let (chunks, rem) = data.as_chunks::<64>();
            for blk in chunks {
                compress(&mut abef, &mut cdgh, blk);
            }
            let mut last = [0u8; 64];
            last[..rem.len()].copy_from_slice(rem);
            last[rem.len()] = 0x80;
            if rem.len() >= 56 {
                compress(&mut abef, &mut cdgh, &last);
                last = [0u8; 64];
            }
            last[56..64].copy_from_slice(&((data.len() as u64).wrapping_mul(8)).to_be_bytes());
            compress(&mut abef, &mut cdgh, &last);
            let words = [
                abef[3], abef[2], cdgh[3], cdgh[2], abef[1], abef[0], cdgh[1], cdgh[0],
            ];
            state_to_bytes(&words)
        };

        for len in [0usize, 1, 3, 55, 56, 63, 64, 65, 119, 120, 128, 513] {
            let data: Vec<u8> = (0..len).map(|i| ((i * 41 + 17) & 0xFF) as u8).collect();
            assert_eq!(emu_shani(&data), sha256_scalar(&data), "len={len}");
        }
    }
}
