//! 硬件自适应 SIMD/加密/解压加速内核与运行时 CPU 特性分派。
//!
//! - x86-64: 运行时探测 SSE2 / SSSE3 / SSE4.1 / PCLMULQDQ / AVX2 / BMI1 / SHA-NI。
//! - AArch64: 运行时探测 NEON / CRC32 / SHA2。
//! - 所有内核均提供按位一致的可移植标量回退，并在测试中支持强制降级校验。

pub(crate) mod crc32;
pub(crate) mod inflate;
pub(crate) mod scan;
pub(crate) mod sha256;
pub(crate) mod utf8;

use std::sync::atomic::{AtomicU8, Ordering};

const INIT_BIT: u8 = 1 << 7;

#[cfg(target_arch = "x86_64")]
pub(crate) const FEAT_SSE2: u8 = 1 << 0;
#[cfg(target_arch = "x86_64")]
pub(crate) const FEAT_SSSE3: u8 = 1 << 1;
#[cfg(target_arch = "x86_64")]
pub(crate) const FEAT_SSE41: u8 = 1 << 2;
#[cfg(target_arch = "x86_64")]
pub(crate) const FEAT_PCLMUL: u8 = 1 << 3;
#[cfg(target_arch = "x86_64")]
pub(crate) const FEAT_AVX2: u8 = 1 << 4;
#[cfg(target_arch = "x86_64")]
pub(crate) const FEAT_SHA: u8 = 1 << 5;

#[cfg(target_arch = "aarch64")]
pub(crate) const FEAT_NEON: u8 = 1 << 0;
#[cfg(target_arch = "aarch64")]
pub(crate) const FEAT_CRC: u8 = 1 << 1;
#[cfg(target_arch = "aarch64")]
pub(crate) const FEAT_SHA2: u8 = 1 << 2;

static CACHED_FEATURES: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    static TEST_FEAT_MASK: std::cell::Cell<u8> = const { std::cell::Cell::new(0xFF) };
}

#[cold]
#[inline(never)]
fn detect_features() -> u8 {
    let mut f = INIT_BIT;
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse2") {
            f |= FEAT_SSE2;
        }
        if std::arch::is_x86_feature_detected!("ssse3") {
            f |= FEAT_SSSE3;
        }
        if std::arch::is_x86_feature_detected!("sse4.1") {
            f |= FEAT_SSE41;
        }
        if std::arch::is_x86_feature_detected!("pclmulqdq") {
            f |= FEAT_PCLMUL;
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            f |= FEAT_AVX2;
        }
        if std::arch::is_x86_feature_detected!("sha") {
            f |= FEAT_SHA;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("neon") {
            f |= FEAT_NEON;
        }
        if std::arch::is_aarch64_feature_detected!("crc") {
            f |= FEAT_CRC;
        }
        if std::arch::is_aarch64_feature_detected!("sha2") {
            f |= FEAT_SHA2;
        }
    }
    CACHED_FEATURES.store(f, Ordering::Relaxed);
    f
}

/// 返回当前 CPU 的硬件能力掩码（热路径仅一次 relaxed 原子读）。
#[inline(always)]
pub(crate) fn features() -> u8 {
    let mut f = CACHED_FEATURES.load(Ordering::Relaxed);
    if f == 0 {
        f = detect_features();
    }
    #[cfg(test)]
    {
        f &= TEST_FEAT_MASK.with(std::cell::Cell::get) | INIT_BIT;
    }
    f
}

/// 测试辅助：在当前线程临时屏蔽指定硬件能力位，用于验证所有回退层级与标量结果完全一致。
#[cfg(test)]
pub(crate) fn with_feature_mask<R>(mask: u8, f: impl FnOnce() -> R) -> R {
    struct Guard(u8);
    impl Drop for Guard {
        fn drop(&mut self) {
            TEST_FEAT_MASK.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_FEAT_MASK.with(|c| c.replace(mask));
    let _g = Guard(prev);
    f()
}

#[cfg(all(test, target_os = "linux"))]
mod guard_page_tests {
    use std::ffi::c_void;

    use super::*;

    const PROT_NONE: i32 = 0;
    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const MAP_PRIVATE: i32 = 0x02;
    const MAP_ANONYMOUS: i32 = 0x20;
    const SC_PAGESIZE: i32 = 30;

    unsafe extern "C" {
        fn sysconf(name: i32) -> isize;
        fn mmap(
            addr: *mut c_void,
            length: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: isize,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, length: usize) -> i32;
    }

    struct GuardedArena {
        base: *mut u8,
        total_len: usize,
        page: usize,
        data_len: usize,
    }

    impl GuardedArena {
        fn new(min_bytes: usize) -> Self {
            // SAFETY: `sysconf(_SC_PAGESIZE)` 为标准 POSIX 查询。
            let page = unsafe { sysconf(SC_PAGESIZE) } as usize;
            assert!(page >= 4096 && page.is_power_of_two());
            let data_pages = min_bytes.max(1).div_ceil(page);
            let data_len = data_pages * page;
            let total_len = data_len + 2 * page;
            // SAFETY: 映射匿名私有页，并在首尾各设置一个 `PROT_NONE` 守卫页。
            let raw = unsafe {
                mmap(
                    std::ptr::null_mut(),
                    total_len,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE | MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(raw, usize::MAX as *mut c_void, "mmap failed");
            let base = raw as *mut u8;
            // SAFETY: 前后守卫页均在本次映射范围内且按页对齐。
            unsafe {
                assert_eq!(mprotect(base as *mut c_void, page, PROT_NONE), 0);
                assert_eq!(
                    mprotect(base.add(page + data_len) as *mut c_void, page, PROT_NONE),
                    0
                );
            }
            Self {
                base,
                total_len,
                page,
                data_len,
            }
        }

        /// 将 `src` 紧贴尾部 `PROT_NONE` 守卫页放置，任何 1 字节尾越界读都会立即 SIGSEGV。
        fn place_at_tail(&mut self, src: &[u8]) -> &[u8] {
            assert!(src.len() <= self.data_len);
            let start = self.page + self.data_len - src.len();
            // SAFETY: `[start..start+src.len()]` 位于中间可读写数据页内。
            unsafe {
                let dst = self.base.add(start);
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
                std::slice::from_raw_parts(dst, src.len())
            }
        }

        /// 将 `src` 紧贴首部 `PROT_NONE` 守卫页放置，任何 1 字节前越界读都会立即 SIGSEGV。
        fn place_at_head(&mut self, src: &[u8]) -> &[u8] {
            assert!(src.len() <= self.data_len);
            let start = self.page;
            // SAFETY: `[start..start+src.len()]` 位于中间可读写数据页内。
            unsafe {
                let dst = self.base.add(start);
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
                std::slice::from_raw_parts(dst, src.len())
            }
        }
    }

    impl Drop for GuardedArena {
        fn drop(&mut self) {
            // SAFETY: 释放由 `mmap` 分配的整块区域。
            unsafe {
                let _ = munmap(self.base as *mut c_void, self.total_len);
            }
        }
    }

    #[test]
    fn all_hw_kernels_have_zero_overread_against_prot_none_guard_pages() {
        let mut arena = GuardedArena::new(64 << 10);
        let masks: &[u8] = {
            #[cfg(target_arch = "x86_64")]
            {
                &[
                    0xFF,
                    FEAT_SSE2 | FEAT_SSSE3 | FEAT_SSE41 | FEAT_PCLMUL,
                    FEAT_SSE2 | FEAT_SSSE3,
                    FEAT_SSE2,
                    0,
                ]
            }
            #[cfg(target_arch = "aarch64")]
            {
                &[0xFF, FEAT_NEON, 0]
            }
            #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
            {
                &[0]
            }
        };

        for &mask in masks {
            with_feature_mask(mask, || {
                // 1. CRC32 / SHA256 / UTF-8 / UTF-16 / Scan 全长度 0..=512 贴尾与贴首校验
                let mut src = vec![0u8; 512];
                for (i, b) in src.iter_mut().enumerate() {
                    *b = b'a' + (i % 26) as u8;
                }
                for len in 0..=512 {
                    let raw = &src[..len];
                    let expected_crc = crc32::crc32_scalar(0, raw);
                    let expected_sha = sha256::sha256_scalar(raw);

                    for tail_mode in [true, false] {
                        let slice = if tail_mode {
                            arena.place_at_tail(raw)
                        } else {
                            arena.place_at_head(raw)
                        };
                        assert_eq!(crc32::crc32(slice), expected_crc);
                        assert_eq!(sha256::sha256(slice), expected_sha);
                        assert!(utf8::is_valid_utf8(slice));
                        assert!(utf8::is_ascii_fast(slice));
                        assert_eq!(scan::find_md_escape(slice), None);
                        assert_eq!(scan::find_cell_special(slice), None);
                        assert_eq!(scan::find_cell_or_escape(slice), None);
                        assert_eq!(scan::find_rtf_delim(slice), None);
                        assert_eq!(scan::find_lt_or_amp(slice), None);
                        assert_eq!(scan::find_tag_delim(slice), None);
                        assert_eq!(scan::is_all_zero(slice), len == 0);
                        assert_eq!(scan::count_byte(slice, b'a'), len.div_ceil(26));
                        assert!(scan::is_clean_squeezed(slice));
                        assert!(scan::is_clean_plain_prose(slice));
                        if len % 2 == 0 {
                            let _ = utf8::decode_utf16(slice, true, false);
                            let _ = utf8::decode_utf16(slice, false, false);
                        }
                    }
                }

                // 1b. 多字节 UTF-8 与非法 UTF-8 贴尾/贴首守卫页校验（命中 Keiser-Lemire 非 ASCII 路径）
                let multi_utf8 = "中文测试🚀éñ日本語".repeat(20);
                let mb = multi_utf8.as_bytes();
                for len in 0..=mb.len().min(200) {
                    let g_tail = arena.place_at_tail(&mb[..len]);
                    assert_eq!(
                        utf8::is_valid_utf8(g_tail),
                        std::str::from_utf8(g_tail).is_ok()
                    );
                    let g_head = arena.place_at_head(&mb[..len]);
                    assert_eq!(
                        utf8::is_valid_utf8(g_head),
                        std::str::from_utf8(g_head).is_ok()
                    );
                }

                // 2. 8 路多缓冲 SHA-256：将 8 份异构长度缓冲分别紧贴独立守卫页尾部
                let mut arenas: Vec<GuardedArena> =
                    (0..8).map(|_| GuardedArena::new(8192)).collect();
                let lens = [0usize, 1, 55, 56, 63, 64, 127, 513];
                let payloads: Vec<Vec<u8>> = lens
                    .iter()
                    .enumerate()
                    .map(|(k, &l)| (0..l).map(|i| ((i * 13 + k * 7) & 0xFF) as u8).collect())
                    .collect();
                let slices: Vec<&[u8]> = arenas
                    .iter_mut()
                    .zip(&payloads)
                    .map(|(a, p)| a.place_at_tail(p))
                    .collect();
                let batch = sha256::sha256_batch(&slices);
                for (got, p) in batch.iter().zip(&payloads) {
                    assert_eq!(*got, sha256::sha256_scalar(p));
                }

                // 3. Inflate：将压缩流紧贴尾部 PROT_NONE 守卫页（覆盖 Stored/Fixed/Dynamic/短偏移/截断流）
                let mut plain_samples: Vec<Vec<u8>> = vec![
                    vec![],
                    vec![b'Z'; 17],
                    vec![b'R'; 10_000],
                    b"abcde".repeat(1500),
                    (0..=255u8).cycle().take(12_345).collect(),
                ];
                let mut rng = 0x1234_5678_9ABC_DEF0u64;
                let mut rnd = vec![0u8; 4096];
                for b in &mut rnd {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    *b = rng as u8;
                }
                plain_samples.push(rnd);
                for plain in &plain_samples {
                    for level in [0u8, 1, 6, 9] {
                        let comp = miniz_oxide::deflate::compress_to_vec(plain, level);
                        let guarded = arena.place_at_tail(&comp);
                        let out = inflate::inflate_raw(guarded, plain.len() + 64, plain.len())
                            .expect("guarded inflate");
                        assert_eq!(out, *plain);
                        // 截断流紧贴守卫页也绝不越界读
                        for cut in [0usize, 1, 2, 7, 8, 15, 16, comp.len().saturating_sub(1)] {
                            if cut < comp.len() {
                                let g_cut = arena.place_at_tail(&comp[..cut]);
                                let _ = inflate::inflate_raw(g_cut, plain.len() + 64, 0);
                            }
                        }
                    }
                }
            });
        }
    }
}
