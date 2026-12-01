//! ISO-3309 / IEEE 802.3 CRC-32（多项式 `0xEDB8_8320`）。
//!
//! - x86-64 PCLMULQDQ + SSE4.1：基于 $\mathbb{F}_2[x]$ 无进位多项式乘法的 4 路 64 B 并行折叠
//!   （Gopal, Ozturk, Guilford et al., Intel 2009: *Fast CRC Computation for Generic
//!   Polynomials Using PCLMULQDQ Instruction*）与 Barrett 规约。
//! - AArch64 CRC32：硬件 `__crc32d`/`__crc32w`/`__crc32h`/`__crc32b` 指令流水线。
//! - 标量回退：Slice-by-8 查表法，与硬件结果按位一致。

const CRC_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut j = 0;
        while j < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            j += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
};

/// 计算 ISO-3309 CRC-32。
#[inline]
pub(crate) fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// 增量计算 ISO-3309 CRC-32（`prev` 为已取反的常规 CRC 值，初始传 `0`）。
#[inline]
pub(crate) fn crc32_update(prev: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        let f = super::features();
        if data.len() >= 64
            && (f & (super::FEAT_PCLMUL | super::FEAT_SSE41))
                == (super::FEAT_PCLMUL | super::FEAT_SSE41)
        {
            // SAFETY: 运行时已探测 CPU 同时支持 PCLMULQDQ 与 SSE4.1。
            return unsafe { crc32_pclmul(prev, data) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if (super::features() & super::FEAT_CRC) != 0 {
            // SAFETY: 运行时已探测 CPU 支持 ARMv8 CRC32 扩展。
            return unsafe { crc32_aarch64(prev, data) };
        }
    }
    crc32_scalar(prev, data)
}

#[inline]
pub(crate) fn crc32_scalar(prev: u32, data: &[u8]) -> u32 {
    let mut c = !prev;
    let (chunks, rest) = data.as_chunks::<8>();
    for chunk in chunks {
        c ^= u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        c = CRC_TABLES[7][(c & 0xFF) as usize]
            ^ CRC_TABLES[6][((c >> 8) & 0xFF) as usize]
            ^ CRC_TABLES[5][((c >> 16) & 0xFF) as usize]
            ^ CRC_TABLES[4][((c >> 24) & 0xFF) as usize]
            ^ CRC_TABLES[3][(hi & 0xFF) as usize]
            ^ CRC_TABLES[2][((hi >> 8) & 0xFF) as usize]
            ^ CRC_TABLES[1][((hi >> 16) & 0xFF) as usize]
            ^ CRC_TABLES[0][((hi >> 24) & 0xFF) as usize];
    }
    for &b in rest {
        c = CRC_TABLES[0][((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "pclmulqdq,sse4.1")]
unsafe fn crc32_pclmul(prev: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::*;

    // Gopal et al. (Intel 2009) 反射 IEEE 802.3 多项式折叠常数（均经 F_2[x] 精确验证）:
    // k1 = rev32(x^544 mod P) << 1, k2 = rev32(x^480 mod P) << 1
    // k3 = rev32(x^160 mod P) << 1, k4 = rev32(x^96  mod P) << 1
    // k5 = rev32(x^64  mod P) << 1, mu = rev33(floor(x^64 / P)), poly = rev33(P)
    const K1: i64 = 0x1_5444_2bd4u64 as i64;
    const K2: i64 = 0x1_c6e4_1596u64 as i64;
    const K3: i64 = 0x1_7519_97d0u64 as i64;
    const K4: i64 = 0x0_ccaa_009eu64 as i64;
    const K5: i64 = 0x1_63cd_6124u64 as i64;
    const MU: i64 = 0x1_f701_1641u64 as i64;
    const POLY: i64 = 0x1_db71_0641u64 as i64;

    debug_assert!(data.len() >= 64);
    let mut ptr = data.as_ptr();
    let mut len = data.len();

    // SAFETY: 调用前提已保证 `len >= 64`，前 4 个 16 B 未对齐加载均在 `data` 边界内。
    let mut x0 = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
    let mut x1 = unsafe { _mm_loadu_si128(ptr.add(16) as *const __m128i) };
    let mut x2 = unsafe { _mm_loadu_si128(ptr.add(32) as *const __m128i) };
    let mut x3 = unsafe { _mm_loadu_si128(ptr.add(48) as *const __m128i) };
    x0 = _mm_xor_si128(x0, _mm_cvtsi32_si128((!prev) as i32));
    ptr = unsafe { ptr.add(64) };
    len -= 64;

    let k12 = _mm_set_epi64x(K2, K1);
    while len >= 64 {
        // SAFETY: 循环条件保证 `[ptr .. ptr + 64)` 严格位于 `data` 内。
        let y0 = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        let y1 = unsafe { _mm_loadu_si128(ptr.add(16) as *const __m128i) };
        let y2 = unsafe { _mm_loadu_si128(ptr.add(32) as *const __m128i) };
        let y3 = unsafe { _mm_loadu_si128(ptr.add(48) as *const __m128i) };

        let t0a = _mm_clmulepi64_si128(x0, k12, 0x00);
        let t0b = _mm_clmulepi64_si128(x0, k12, 0x11);
        let t1a = _mm_clmulepi64_si128(x1, k12, 0x00);
        let t1b = _mm_clmulepi64_si128(x1, k12, 0x11);
        let t2a = _mm_clmulepi64_si128(x2, k12, 0x00);
        let t2b = _mm_clmulepi64_si128(x2, k12, 0x11);
        let t3a = _mm_clmulepi64_si128(x3, k12, 0x00);
        let t3b = _mm_clmulepi64_si128(x3, k12, 0x11);

        x0 = _mm_xor_si128(_mm_xor_si128(t0a, t0b), y0);
        x1 = _mm_xor_si128(_mm_xor_si128(t1a, t1b), y1);
        x2 = _mm_xor_si128(_mm_xor_si128(t2a, t2b), y2);
        x3 = _mm_xor_si128(_mm_xor_si128(t3a, t3b), y3);

        ptr = unsafe { ptr.add(64) };
        len -= 64;
    }

    // 将 4 个 128-bit 累加器折叠为单个 128-bit 寄存器
    let k34 = _mm_set_epi64x(K4, K3);
    x1 = _mm_xor_si128(
        _mm_xor_si128(
            _mm_clmulepi64_si128(x0, k34, 0x00),
            _mm_clmulepi64_si128(x0, k34, 0x11),
        ),
        x1,
    );
    x2 = _mm_xor_si128(
        _mm_xor_si128(
            _mm_clmulepi64_si128(x1, k34, 0x00),
            _mm_clmulepi64_si128(x1, k34, 0x11),
        ),
        x2,
    );
    let mut x = _mm_xor_si128(
        _mm_xor_si128(
            _mm_clmulepi64_si128(x2, k34, 0x00),
            _mm_clmulepi64_si128(x2, k34, 0x11),
        ),
        x3,
    );

    // 折叠剩余 16 B 块
    while len >= 16 {
        // SAFETY: 循环条件保证 `[ptr .. ptr + 16)` 严格位于 `data` 内。
        let y = unsafe { _mm_loadu_si128(ptr as *const __m128i) };
        x = _mm_xor_si128(
            _mm_xor_si128(
                _mm_clmulepi64_si128(x, k34, 0x00),
                _mm_clmulepi64_si128(x, k34, 0x11),
            ),
            y,
        );
        ptr = unsafe { ptr.add(16) };
        len -= 16;
    }

    // 128-bit -> 64-bit 折叠：先用 k4(96) 折叠低 64 位，再用 k5(64) 折叠低 32 位
    let lo_mask = _mm_set_epi32(0, 0, 0, -1);
    let t = _mm_clmulepi64_si128(x, k34, 0x10);
    x = _mm_xor_si128(t, _mm_srli_si128(x, 8));
    let k5 = _mm_set_epi64x(0, K5);
    let t2 = _mm_clmulepi64_si128(_mm_and_si128(x, lo_mask), k5, 0x00);
    x = _mm_xor_si128(t2, _mm_srli_si128(x, 4));

    // Barrett 规约至 32-bit CRC
    let mu_poly = _mm_set_epi64x(POLY, MU);
    let q = _mm_clmulepi64_si128(_mm_and_si128(x, lo_mask), mu_poly, 0x00);
    let prod = _mm_clmulepi64_si128(_mm_and_si128(q, lo_mask), mu_poly, 0x10);
    let mut c = _mm_extract_epi32(_mm_xor_si128(x, prod), 1) as u32;

    // 尾部 < 16 B 用标量单字节表收尾（零越界读）
    if len > 0 {
        // SAFETY: `[ptr .. ptr + len)` 为原切片尾部，完全有效。
        let tail = unsafe { std::slice::from_raw_parts(ptr, len) };
        for &b in tail {
            c = CRC_TABLES[0][((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
        }
    }
    !c
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32_aarch64(prev: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::*;

    let mut c = !prev;
    let mut ptr = data.as_ptr();
    let mut len = data.len();
    while len >= 8 {
        // SAFETY: 循环条件保证 `[ptr .. ptr + 8)` 位于 `data` 内。
        let v = unsafe { (ptr as *const u64).read_unaligned().to_le() };
        c = __crc32d(c, v);
        ptr = unsafe { ptr.add(8) };
        len -= 8;
    }
    if len >= 4 {
        // SAFETY: `len >= 4`。
        let v = unsafe { (ptr as *const u32).read_unaligned().to_le() };
        c = __crc32w(c, v);
        ptr = unsafe { ptr.add(4) };
        len -= 4;
    }
    if len >= 2 {
        // SAFETY: `len >= 2`。
        let v = unsafe { (ptr as *const u16).read_unaligned().to_le() };
        c = __crc32h(c, v);
        ptr = unsafe { ptr.add(2) };
        len -= 2;
    }
    if len == 1 {
        // SAFETY: `len == 1`。
        c = __crc32b(c, unsafe { *ptr });
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pclmul_and_hw_match_scalar_across_all_boundaries() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_scalar(0, b"123456789"), 0xCBF4_3926);
        let mut buf = vec![0u8; 2049];
        let mut seed = 0x1234_5678_9abc_def0u64;
        for b in &mut buf {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *b = seed as u8;
        }
        for len in 0..=2049 {
            let s = &buf[..len];
            let expected = crc32_scalar(0, s);
            assert_eq!(crc32(s), expected, "len={len}");
            // 增量初始值也必须完全一致
            let seed_crc = (len as u32).wrapping_mul(0x9E37_79B9);
            assert_eq!(
                crc32_update(seed_crc, s),
                crc32_scalar(seed_crc, s),
                "incremental len={len}"
            );
        }
    }
}
