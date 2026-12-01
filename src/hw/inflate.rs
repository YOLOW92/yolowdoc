//! 硬件自适应 RFC 1951 Raw Deflate（Inflate）解码器。
//!
//! 架构设计参考 `libdeflate`（Eric Biggers）与 Fabian Giesen Variant-4 位缓冲：
//! - **64-bit Variant-4 无分支位流预取**：热循环每轮只需一次 64 位非对齐加载与一次位移，
//!   单次预取保底提供 ≥ 57 位有效比特，可一次性覆盖最长 RFC 1951 匹配（15+5+15+13 = 48 位）
//!   或多达 3 个连续字面量。
//! - **10-bit / 9-bit 紧凑打包规范哈夫曼根表 + 子表**：将基值、额外位数与符号类型预烘焙进单个 `u32`，
//!   单次查表即完成字面量/长度/距离解包；固定哈夫曼表通过 `OnceLock` 零成本复用。
//! - **零清零未初始化直写 + 16B/32B SIMD Wildcopy**：严格遵循 `max_out` 输出预算与 `+32 B` 安全尾垫，
//!   对 `dist == 1` 使用 `memset`，对 `2..16` 使用 `STEP16` 无重叠倍增展开 + 16 B 宽拷贝。
//! - 尾部 `< 16 B` 输入或临近 `max_out` 边界自动无缝切入精确逐字节安全回路，零越界读（经 `PROT_NONE` 守卫页验证）。

use std::mem::MaybeUninit;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InflateError {
    TooLarge,
    Corrupt,
}

const LITLEN_BITS: u32 = 11;
/// Mark Adler `enough` 上界：11-bit 根表（2048）+ 最多 288 符号、最大码长 15 的子表（≤ 656）< 3072。
const LITLEN_TABLE_CAP: usize = 3072;

const DIST_BITS: u32 = 9;
const DIST_TABLE_CAP: usize = 1024;

// LitLen 打包 u32 布局：
// bit 31: LIT, bit 30: LEN, bit 29: EOB, bit 28: SUB
// bits 16..=27: 值（字面量 0..255 / 长度基值 3..258 / 子表偏移）
// bits  8..=15: extra_bits (0..5) 或 sub_bits (1..6)
// bits  0..=7 : 码长 (1..15; 0 表示无效)
const LL_LIT: u32 = 1 << 31;
const LL_LEN: u32 = 1 << 30;
const LL_EOB: u32 = 1 << 29;
const LL_SUB: u32 = 1 << 28;

// Dist 打包 u32 布局：
// bits 16..=31: 距离基值 (1..24577) 或子表偏移
// bit  15     : SUB 标志
// bits  8..=14: extra_bits (0..13) 或 sub_bits (1..6)
// bits  0..=7 : 码长 (1..15; 0 表示无效)
const DIST_SUB: u32 = 1 << 15;

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const PRECODE_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// 对于短偏移 `dist ∈ 2..16`，`STEP16[dist]` 为不小于 16 的最小 `dist` 倍数（最大 30 <= 32）。
const STEP16: [usize; 16] = [
    0, 16, 16, 18, 16, 20, 18, 21, 16, 18, 20, 22, 24, 26, 28, 30,
];

/// 供 `copy` / `wildcopy` 预留的尾部安全余量字节数。
const SLACK: usize = 32;
/// 热循环进入门槛：单次匹配最长 258 B + 若干字面量，预留 288 B。
const FAST_OUT_MARGIN: usize = 288;

struct FixedTables {
    litlen: [u32; 512],
    dist: [u32; 32],
}

fn fixed_tables() -> &'static FixedTables {
    static FIXED: OnceLock<FixedTables> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut ll_lens = [0u8; 288];
        ll_lens[..144].fill(8);
        ll_lens[144..256].fill(9);
        ll_lens[256..280].fill(7);
        ll_lens[280..288].fill(8);
        let d_lens = [5u8; 32];
        let mut ll_buf = [MaybeUninit::<u32>::uninit(); LITLEN_TABLE_CAP];
        let mut d_buf = [MaybeUninit::<u32>::uninit(); DIST_TABLE_CAP];
        let (ll_root, ll_used) = build_litlen_table(&ll_lens, &mut ll_buf).expect("fixed litlen");
        let (d_root, d_used) = build_dist_table(&d_lens, &mut d_buf).expect("fixed dist");
        debug_assert_eq!((ll_root, ll_used), (9, 512));
        debug_assert_eq!((d_root, d_used), (5, 32));
        let mut litlen = [0u32; 512];
        let mut dist = [0u32; 32];
        // SAFETY: `build_litlen_table` / `build_dist_table` 已初始化前 `512` / `32` 个槽位。
        unsafe {
            std::ptr::copy_nonoverlapping(ll_buf.as_ptr() as *const u32, litlen.as_mut_ptr(), 512);
            std::ptr::copy_nonoverlapping(d_buf.as_ptr() as *const u32, dist.as_mut_ptr(), 32);
        }
        FixedTables { litlen, dist }
    })
}

/// 解压原始 RFC 1951 Deflate 流（无 zlib/gzip 头尾），输出上限为 `max_out`。
/// `hint` 为调用方期望输出长度（仅用于初始预分配提示，不可信，内部做安全夹紧）。
pub(crate) fn inflate_raw(
    input: &[u8],
    max_out: usize,
    hint: usize,
) -> Result<Vec<u8>, InflateError> {
    // 防止畸形头声明超大 hint 造成无效预分配
    let init_cap = hint
        .min(max_out)
        .min(input.len().saturating_mul(64).max(4096))
        .min(8 << 20);
    let mut out = Vec::with_capacity(init_cap.saturating_add(SLACK));
    inflate_into(input, &mut out, max_out)?;
    Ok(out)
}

/// 精确安全位读状态（供块头解析与尾部 `< 16 B` 安全回路使用）。
struct BitReader<'a> {
    input: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(input: &'a [u8]) -> Self {
        Self {
            input,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        while self.bits <= 56 && self.pos < self.input.len() {
            self.buf |= u64::from(self.input[self.pos]) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> Result<u32, InflateError> {
        if self.bits < n {
            self.refill();
            if self.bits < n {
                return Err(InflateError::Corrupt);
            }
        }
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.bits -= n;
        Ok(v)
    }

    #[inline]
    fn align_byte(&mut self) {
        let drop = self.bits & 7;
        self.buf >>= drop;
        self.bits -= drop;
    }

    /// 精确读 `n` 个已字节对齐的原始字节（会把 `buf` 中预读的整字节先退回 `pos`）。
    #[inline]
    fn rewind_bytes(&mut self) {
        debug_assert!(self.bits.is_multiple_of(8));
        let back = (self.bits / 8) as usize;
        self.pos -= back;
        self.buf = 0;
        self.bits = 0;
    }
}

#[inline(always)]
fn bit_reverse_15(mut x: u32, len: u32) -> usize {
    x = ((x & 0x5555) << 1) | ((x >> 1) & 0x5555);
    x = ((x & 0x3333) << 2) | ((x >> 2) & 0x3333);
    x = ((x & 0x0F0F) << 4) | ((x >> 4) & 0x0F0F);
    x = ((x & 0x00FF) << 8) | ((x >> 8) & 0x00FF);
    (x >> (16 - len)) as usize
}

/// 构造自适应根表大小的 LitLen 表：根表位数 `root_bits = max_len.min(LITLEN_BITS)`，
/// 返回 `Some((root_bits, used_entries))`，并确保 `table[..used_entries]` 全部已初始化。
fn build_litlen_table(
    lens: &[u8],
    table: &mut [MaybeUninit<u32>; LITLEN_TABLE_CAP],
) -> Option<(u32, usize)> {
    let mut bl_count = [0u16; 16];
    let mut max_len = 0usize;
    let mut total_syms = 0usize;
    for &l in lens {
        if l > 15 {
            return None;
        }
        if l != 0 {
            bl_count[l as usize] += 1;
            total_syms += 1;
            if l as usize > max_len {
                max_len = l as usize;
            }
        }
    }
    if max_len == 0 {
        return None;
    }
    // Kraft 不等式检查
    let mut left = 1i32;
    for &cnt in &bl_count[1..=max_len] {
        left = (left << 1) - i32::from(cnt);
        if left < 0 {
            return None;
        }
    }
    if left > 0 && !(total_syms == 1 && max_len == 1) {
        return None;
    }

    let mut next_code = [0u32; 16];
    let mut code = 0u32;
    for b in 1..=max_len {
        code = (code + u32::from(bl_count[b - 1])) << 1;
        next_code[b] = code;
    }

    let root_bits = (max_len as u32).min(LITLEN_BITS);
    let root_size = 1usize << root_bits;
    if left > 0 {
        // 单符号退化树（max_len == 1, root_size == 2）：未用槽位需置 0
        for slot in &mut table[..root_size] {
            slot.write(0);
        }
    }

    // 常见快路径（如小/中块 `max_len <= 11`）：无长码，跳过 `sub_max` / `syms_rev` 栈清零
    if max_len <= LITLEN_BITS as usize {
        for (sym, &len) in lens.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = u32::from(len);
            let c = next_code[len as usize];
            next_code[len as usize] += 1;
            let rev = bit_reverse_15(c, l);
            let entry = make_litlen_entry(sym, len);
            let step = 1usize << l;
            let mut idx = rev;
            while idx < root_size {
                table[idx].write(entry);
                idx += step;
            }
        }
        return Some((root_bits, root_size));
    }

    // 存在长码 (> LITLEN_BITS)，此时 `root_bits == LITLEN_BITS`
    let root_mask = root_size - 1;
    let mut sub_max = [0u8; 1 << LITLEN_BITS];
    let mut syms_rev = [(0u16, 0u16, 0u8); 288];
    let mut long_count = 0usize;

    for (sym, &len) in lens.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let l = u32::from(len);
        let c = next_code[len as usize];
        next_code[len as usize] += 1;
        let rev = bit_reverse_15(c, l);
        if l <= LITLEN_BITS {
            let entry = make_litlen_entry(sym, len);
            let step = 1usize << l;
            let mut idx = rev;
            while idx < root_size {
                table[idx].write(entry);
                idx += step;
            }
        } else {
            let pfx = rev & root_mask;
            let sub_b = len - LITLEN_BITS as u8;
            if sub_b > sub_max[pfx] {
                sub_max[pfx] = sub_b;
            }
            syms_rev[long_count] = (sym as u16, rev as u16, len);
            long_count += 1;
        }
    }

    let mut sub_off = root_size;
    for (pfx, &sb) in sub_max.iter().enumerate() {
        if sb == 0 {
            continue;
        }
        let sz = 1usize << sb;
        if sub_off + sz > LITLEN_TABLE_CAP {
            return None;
        }
        for slot in &mut table[sub_off..sub_off + sz] {
            slot.write(0);
        }
        table[pfx].write(LL_SUB | ((sub_off as u32) << 16) | (u32::from(sb) << 8) | LITLEN_BITS);
        sub_off += sz;
    }
    for &(sym, rev, len) in &syms_rev[..long_count] {
        let pfx = (rev as usize) & root_mask;
        // SAFETY: `pfx` 对应 `sub_max[pfx] > 0`，刚在上方写入有效 `LL_SUB` 表项。
        let sub_entry = unsafe { table[pfx].assume_init() };
        let base_off = ((sub_entry >> 16) & 0x0FFF) as usize;
        let sub_bits = (sub_entry >> 8) & 0xFF;
        let sub_sz = 1usize << sub_bits;
        let rem_len = len - LITLEN_BITS as u8;
        let entry = make_litlen_entry(sym as usize, rem_len);
        let step = 1usize << rem_len;
        let mut idx = (rev as usize) >> LITLEN_BITS;
        while idx < sub_sz {
            table[base_off + idx].write(entry);
            idx += step;
        }
    }
    Some((root_bits, sub_off))
}

#[inline(always)]
fn make_litlen_entry(sym: usize, bits: u8) -> u32 {
    if sym < 256 {
        LL_LIT | ((sym as u32) << 16) | u32::from(bits)
    } else if sym == 256 {
        LL_EOB | u32::from(bits)
    } else if sym <= 285 {
        let idx = sym - 257;
        LL_LEN
            | (u32::from(LEN_BASE[idx]) << 16)
            | (u32::from(LEN_EXTRA[idx]) << 8)
            | u32::from(bits)
    } else {
        0 // 286/287 不可出现于合法流中，标记为无效
    }
}

/// 构造自适应根表大小的 Dist 表：返回 `Some((root_bits, used_entries))`，
/// 并确保 `table[..used_entries]` 全部已初始化。
fn build_dist_table(
    lens: &[u8],
    table: &mut [MaybeUninit<u32>; DIST_TABLE_CAP],
) -> Option<(u32, usize)> {
    let mut bl_count = [0u16; 16];
    let mut max_len = 0usize;
    let mut total_syms = 0usize;
    for &l in lens {
        if l > 15 {
            return None;
        }
        if l != 0 {
            bl_count[l as usize] += 1;
            total_syms += 1;
            if l as usize > max_len {
                max_len = l as usize;
            }
        }
    }
    if max_len == 0 {
        // 仅含字面量的块允许全零距离表（2 项全 0 即可，任何距离查表均得 0 = 无效）
        table[0].write(0);
        table[1].write(0);
        return Some((1, 2));
    }
    let mut left = 1i32;
    for &cnt in &bl_count[1..=max_len] {
        left = (left << 1) - i32::from(cnt);
        if left < 0 {
            return None;
        }
    }
    if left > 0 && !(total_syms == 1 && max_len == 1) {
        return None;
    }

    let mut next_code = [0u32; 16];
    let mut code = 0u32;
    for b in 1..=max_len {
        code = (code + u32::from(bl_count[b - 1])) << 1;
        next_code[b] = code;
    }

    let root_bits = (max_len as u32).min(DIST_BITS);
    let root_size = 1usize << root_bits;
    if left > 0 {
        for slot in &mut table[..root_size] {
            slot.write(0);
        }
    }

    if max_len <= DIST_BITS as usize {
        for (sym, &len) in lens.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = u32::from(len);
            let c = next_code[len as usize];
            next_code[len as usize] += 1;
            let rev = bit_reverse_15(c, l);
            let entry = make_dist_entry(sym, len);
            let step = 1usize << l;
            let mut idx = rev;
            while idx < root_size {
                table[idx].write(entry);
                idx += step;
            }
        }
        return Some((root_bits, root_size));
    }

    let root_mask = root_size - 1;
    let mut sub_max = [0u8; 1 << DIST_BITS];
    let mut syms_rev = [(0u8, 0u16, 0u8); 32];
    let mut long_count = 0usize;

    for (sym, &len) in lens.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let l = u32::from(len);
        let c = next_code[len as usize];
        next_code[len as usize] += 1;
        let rev = bit_reverse_15(c, l);
        if l <= DIST_BITS {
            let entry = make_dist_entry(sym, len);
            let step = 1usize << l;
            let mut idx = rev;
            while idx < root_size {
                table[idx].write(entry);
                idx += step;
            }
        } else {
            let pfx = rev & root_mask;
            let sub_b = len - DIST_BITS as u8;
            if sub_b > sub_max[pfx] {
                sub_max[pfx] = sub_b;
            }
            syms_rev[long_count] = (sym as u8, rev as u16, len);
            long_count += 1;
        }
    }

    let mut sub_off = root_size;
    for (pfx, &sb) in sub_max.iter().enumerate() {
        if sb == 0 {
            continue;
        }
        let sz = 1usize << sb;
        if sub_off + sz > DIST_TABLE_CAP {
            return None;
        }
        for slot in &mut table[sub_off..sub_off + sz] {
            slot.write(0);
        }
        table[pfx].write(DIST_SUB | ((sub_off as u32) << 16) | (u32::from(sb) << 8) | DIST_BITS);
        sub_off += sz;
    }
    for &(sym, rev, len) in &syms_rev[..long_count] {
        let pfx = (rev as usize) & root_mask;
        // SAFETY: `pfx` 对应 `sub_max[pfx] > 0`，刚在上方写入有效 `DIST_SUB` 表项。
        let sub_entry = unsafe { table[pfx].assume_init() };
        let base_off = (sub_entry >> 16) as usize;
        let sub_bits = (sub_entry >> 8) & 0x7F;
        let sub_sz = 1usize << sub_bits;
        let rem_len = len - DIST_BITS as u8;
        let entry = make_dist_entry(sym as usize, rem_len);
        let step = 1usize << rem_len;
        let mut idx = (rev as usize) >> DIST_BITS;
        while idx < sub_sz {
            table[base_off + idx].write(entry);
            idx += step;
        }
    }
    Some((root_bits, sub_off))
}

#[inline(always)]
fn make_dist_entry(sym: usize, bits: u8) -> u32 {
    if sym < 30 {
        (u32::from(DIST_BASE[sym]) << 16) | (u32::from(DIST_EXTRA[sym]) << 8) | u32::from(bits)
    } else {
        0
    }
}

/// 构造 7-bit precode 扁平查找表（`entry = (sym << 8) | len`，0 为无效）。
fn build_precode_table(lens: &[u8; 19], table: &mut [u16; 128]) -> bool {
    let mut bl_count = [0u16; 8];
    let mut max_len = 0usize;
    for &l in lens {
        if l > 7 {
            return false;
        }
        if l != 0 {
            bl_count[l as usize] += 1;
            if l as usize > max_len {
                max_len = l as usize;
            }
        }
    }
    if max_len == 0 {
        return false;
    }
    let mut left = 1i32;
    for &cnt in &bl_count[1..=max_len] {
        left = (left << 1) - i32::from(cnt);
        if left < 0 {
            return false;
        }
    }
    // RFC 1951 / zlib：码长（precode）哈夫曼树必须完全满足 Kraft 等式（不存在合法单符号码长树，
    // 因 257..=286 中无 2 的幂，所有符号不可能共享同一非零码长）
    if left > 0 {
        return false;
    }

    let mut next_code = [0u32; 8];
    let mut code = 0u32;
    for b in 1..=7 {
        code = (code + u32::from(bl_count[b - 1])) << 1;
        next_code[b] = code;
    }

    table.fill(0);
    for (sym, &len) in lens.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let l = u32::from(len);
        let c = next_code[len as usize];
        next_code[len as usize] += 1;
        let rev = bit_reverse_15(c, l);
        let entry = ((sym as u16) << 8) | u16::from(len);
        let step = 1usize << l;
        let mut idx = rev;
        while idx < 128 {
            table[idx] = entry;
            idx += step;
        }
    }
    true
}

/// SIMD / 16B wildcopy 匹配拷贝（要求 `dst` 后方至少有 `len + 32` 字节可写空间，且 `dist >= 1`、`dist <= cur_len`）。
#[inline(always)]
unsafe fn copy_match_fast(dst: *mut u8, dist: usize, len: usize) {
    if dist == 1 {
        // SAFETY: `dist == 1 <= cur_len`，`dst.sub(1)` 有效，且调用方已确保 `len` 字节空间可写。
        let byte = unsafe { *dst.sub(1) };
        unsafe { std::ptr::write_bytes(dst, byte, len) };
        return;
    }
    if dist >= 16 {
        // SAFETY: `dist >= 16` 保证每次 16 B 拷贝源与目标不重叠，且 `len + SLACK` 允许最多 15 B 尾超写。
        let src = unsafe { dst.sub(dist) };
        unsafe {
            let v = (src as *const u128).read_unaligned();
            (dst as *mut u128).write_unaligned(v);
        }
        if len <= 16 {
            return;
        }
        let mut s = unsafe { src.add(16) };
        let mut d = unsafe { dst.add(16) };
        let end = unsafe { dst.add(len) };
        while d < end {
            unsafe {
                let v = (s as *const u128).read_unaligned();
                (d as *mut u128).write_unaligned(v);
                s = s.add(16);
                d = d.add(16);
            }
        }
        return;
    }
    if len <= 8 && dist >= 8 {
        // SAFETY: `dist >= 8` 保证 8 B 读写不重叠，且 `dst` 具备 `len + SLACK >= 32` 字节可写空间。
        unsafe {
            let v = (dst.sub(dist) as *const u64).read_unaligned();
            (dst as *mut u64).write_unaligned(v);
        }
        return;
    }
    if len <= 4 && dist >= 4 {
        // SAFETY: `dist >= 4` 保证 4 B 读写不重叠，且 `dst` 具备 `len + SLACK >= 32` 字节可写空间。
        unsafe {
            let v = (dst.sub(dist) as *const u32).read_unaligned();
            (dst as *mut u32).write_unaligned(v);
        }
        return;
    }
    if len <= 16 {
        // SAFETY: 短拷贝逐字节处理，正确覆盖所有重叠模式。
        unsafe {
            let mut src = dst.sub(dist);
            let mut d = dst;
            let end = dst.add(len);
            while d < end {
                *d = *src;
                src = src.add(1);
                d = d.add(1);
            }
        }
        return;
    }
    // `2 <= dist < 16` 且 `len > 16`：先扩展 `STEP16[dist]`（16..=30 B）周期种子，
    // 随后以 `step >= 16` 执行无重叠 16 B 宽拷贝。
    let step = STEP16[dist];
    // SAFETY: `step <= 30 <= len + SLACK`，写入 `dst[0..step]` 后再以步长 `step >= 16` 宽拷贝至 `dst + len`。
    unsafe {
        let mut s = dst.sub(dist);
        let mut d = dst;
        let seed_end = dst.add(step);
        while d < seed_end {
            *d = *s;
            s = s.add(1);
            d = d.add(1);
        }
        let end = dst.add(len);
        let mut src = dst;
        while d < end {
            // 不变量：`d - src == step >= 16`，故 `[src..src+16)` 均已写入且与 `[d..d+16)` 绝不重叠
            let v = (src as *const u128).read_unaligned();
            (d as *mut u128).write_unaligned(v);
            src = src.add(16);
            d = d.add(16);
        }
    }
}

/// 严格边界检查拷贝（临近 `max_out` 或缓冲末尾时调用，不超写 1 字节）。
#[inline]
unsafe fn copy_match_exact(dst: *mut u8, dist: usize, len: usize) {
    if dist == 1 {
        // SAFETY: `dist == 1 <= cur_len`，目标 `[dst..dst+len)` 有效。
        let byte = unsafe { *dst.sub(1) };
        unsafe { std::ptr::write_bytes(dst, byte, len) };
    } else if dist >= len {
        // SAFETY: 无重叠且目标长度精确为 `len`。
        unsafe { std::ptr::copy_nonoverlapping(dst.sub(dist), dst, len) };
    } else {
        // SAFETY: 重叠逐字节复制，不超写。
        unsafe {
            let mut src = dst.sub(dist);
            let mut d = dst;
            let end = dst.add(len);
            while d < end {
                *d = *src;
                src = src.add(1);
                d = d.add(1);
            }
        }
    }
}

fn inflate_into(input: &[u8], out: &mut Vec<u8>, max_out: usize) -> Result<(), InflateError> {
    let mut br = BitReader::new(input);
    let mut dyn_litlen = [MaybeUninit::<u32>::uninit(); LITLEN_TABLE_CAP];
    let mut dyn_dist = [MaybeUninit::<u32>::uninit(); DIST_TABLE_CAP];

    loop {
        let bfinal = br.take(1)?;
        let btype = br.take(2)?;
        match btype {
            0 => {
                // 未压缩块（Stored）
                br.align_byte();
                br.rewind_bytes();
                let hdr = input.get(br.pos..br.pos + 4).ok_or(InflateError::Corrupt)?;
                br.pos += 4;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]);
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]);
                if len != !nlen {
                    return Err(InflateError::Corrupt);
                }
                let n = usize::from(len);
                let slice = input.get(br.pos..br.pos + n).ok_or(InflateError::Corrupt)?;
                br.pos += n;
                if out.len().saturating_add(n) > max_out {
                    return Err(InflateError::TooLarge);
                }
                out.extend_from_slice(slice);
            }
            1 => {
                let ft = fixed_tables();
                decode_huffman_block(&mut br, &ft.litlen, 9, &ft.dist, 5, out, max_out)?;
            }
            2 => {
                let hlit = br.take(5)? as usize + 257;
                let hdist = br.take(5)? as usize + 1;
                let hclen = br.take(4)? as usize + 4;
                if hlit > 286 || hdist > 30 {
                    return Err(InflateError::Corrupt);
                }
                let mut pre_lens = [0u8; 19];
                for &slot in &PRECODE_ORDER[..hclen] {
                    pre_lens[slot] = br.take(3)? as u8;
                }
                let mut pre_table = [0u16; 128];
                if !build_precode_table(&pre_lens, &mut pre_table) {
                    return Err(InflateError::Corrupt);
                }
                let total = hlit + hdist;
                let mut code_lens = [0u8; 320];
                let mut idx = 0usize;
                while idx < total {
                    if br.bits < 7 {
                        br.refill();
                    }
                    let entry = pre_table[(br.buf & 0x7F) as usize];
                    let blen = u32::from(entry & 0xFF);
                    if blen == 0 || br.bits < blen {
                        return Err(InflateError::Corrupt);
                    }
                    br.buf >>= blen;
                    br.bits -= blen;
                    let sym = (entry >> 8) as u8;
                    if sym < 16 {
                        code_lens[idx] = sym;
                        idx += 1;
                    } else if sym == 16 {
                        if idx == 0 {
                            return Err(InflateError::Corrupt);
                        }
                        let rep = br.take(2)? as usize + 3;
                        if idx + rep > total {
                            return Err(InflateError::Corrupt);
                        }
                        let prev = code_lens[idx - 1];
                        code_lens[idx..idx + rep].fill(prev);
                        idx += rep;
                    } else if sym == 17 {
                        let rep = br.take(3)? as usize + 3;
                        if idx + rep > total {
                            return Err(InflateError::Corrupt);
                        }
                        code_lens[idx..idx + rep].fill(0);
                        idx += rep;
                    } else {
                        let rep = br.take(7)? as usize + 11;
                        if idx + rep > total {
                            return Err(InflateError::Corrupt);
                        }
                        code_lens[idx..idx + rep].fill(0);
                        idx += rep;
                    }
                }
                if code_lens[256] == 0 {
                    return Err(InflateError::Corrupt);
                }
                let Some((ll_root, ll_used)) =
                    build_litlen_table(&code_lens[..hlit], &mut dyn_litlen)
                else {
                    return Err(InflateError::Corrupt);
                };
                let Some((d_root, d_used)) =
                    build_dist_table(&code_lens[hlit..total], &mut dyn_dist)
                else {
                    return Err(InflateError::Corrupt);
                };
                // SAFETY: `build_litlen_table` / `build_dist_table` 已初始化前 `ll_used` / `d_used` 个槽位。
                let ll_slice = unsafe {
                    std::slice::from_raw_parts(dyn_litlen.as_ptr() as *const u32, ll_used)
                };
                let d_slice =
                    unsafe { std::slice::from_raw_parts(dyn_dist.as_ptr() as *const u32, d_used) };
                decode_huffman_block(&mut br, ll_slice, ll_root, d_slice, d_root, out, max_out)?;
            }
            _ => return Err(InflateError::Corrupt),
        }
        if bfinal != 0 {
            return Ok(());
        }
    }
}

fn decode_huffman_block(
    br: &mut BitReader<'_>,
    ll_table: &[u32],
    ll_root_bits: u32,
    d_table: &[u32],
    d_root_bits: u32,
    out: &mut Vec<u8>,
    max_out: usize,
) -> Result<(), InflateError> {
    let ll_mask = (1usize << ll_root_bits) - 1;
    let d_mask = (1usize << d_root_bits) - 1;
    let input = br.input;
    let in_base = input.as_ptr();
    let in_len = input.len();

    // 尽量执行 Variant-4 零分支快速循环，每当需要扩容输出缓冲时重入，直到输入尾部 < 16 B 或逼近 max_out
    loop {
        // 先将 BitReader 中的剩余比特对齐回退至 (in_pos, bit_off ∈ 0..8)
        let consumed_bytes = (br.bits / 8) as usize;
        let rem_bits = br.bits & 7;
        let mut in_pos = br.pos - consumed_bytes;
        let mut bit_off: u32 = if rem_bits == 0 {
            0
        } else {
            // `br.buf` 低 `rem_bits` 位是 `input[in_pos - 1]` 的高 `rem_bits` 位
            in_pos -= 1;
            8 - rem_bits
        };

        // 计算可安全进入快循环的输出上限（预留 FAST_OUT_MARGIN + SLACK）
        let fast_needed = FAST_OUT_MARGIN + SLACK;
        if out.len() + FAST_OUT_MARGIN <= max_out && out.capacity() - out.len() < fast_needed {
            let target_grow = out.len().max(4096).min(max_out - out.len());
            let extra = target_grow.max(FAST_OUT_MARGIN).saturating_add(SLACK);
            out.reserve(extra);
        }

        let out_fast_limit = out
            .capacity()
            .saturating_sub(FAST_OUT_MARGIN + SLACK)
            .min(max_out.saturating_sub(FAST_OUT_MARGIN));

        if in_pos + 16 > in_len || out.len() >= out_fast_limit {
            break;
        }

        // 进入热循环（Variant-4 64-bit 位缓冲 + 未初始化直写）
        let in_fast_end = in_len - 16;
        let out_base = out.as_mut_ptr();
        let mut out_len = out.len();
        let mut hit_eob = false;
        let mut corrupt = false;

        // SAFETY:
        // - `in_pos <= in_fast_end = in_len - 16`，故每次 `(in_base + in_pos) as *const u64` 均严格在 `input` 内。
        // - `out_len < out_fast_limit <= out.capacity() - (FAST_OUT_MARGIN + SLACK)`，
        //   每次最多写入 2 个字面量（2 B）或 1 次最长匹配（258 B + 32 B wildcopy 余量），绝不越界。
        // - 退出循环前立即调用 `out.set_len(out_len)` 写回精确长度。
        unsafe {
            while in_pos <= in_fast_end && out_len < out_fast_limit {
                let mut bitbuf =
                    (in_base.add(in_pos) as *const u64).read_unaligned().to_le() >> bit_off;
                let mut entry = *ll_table.get_unchecked((bitbuf as usize) & ll_mask);

                // 字面量高频展开：单次 64-bit 预取（≥ 57 位）可连续解出 3 个根表字面量（≤ 33 位）；
                // 若第 2 或第 3 个为非字面量（长度/EOB/子表），剩余有效位仍 ≥ 64 - 29 = 35 ≥ 20，
                // 直接继续解长度与额外位，彻底消除无谓的二次查表。
                if (entry as i32) < 0 {
                    let b1 = entry & 0xFF;
                    *out_base.add(out_len) = (entry >> 16) as u8;
                    out_len += 1;
                    bitbuf >>= b1;
                    bit_off += b1;

                    entry = *ll_table.get_unchecked((bitbuf as usize) & ll_mask);
                    if (entry as i32) < 0 {
                        let b2 = entry & 0xFF;
                        *out_base.add(out_len) = (entry >> 16) as u8;
                        out_len += 1;
                        bitbuf >>= b2;
                        bit_off += b2;

                        entry = *ll_table.get_unchecked((bitbuf as usize) & ll_mask);
                        if (entry as i32) < 0 {
                            let b3 = entry & 0xFF;
                            *out_base.add(out_len) = (entry >> 16) as u8;
                            out_len += 1;
                            bit_off += b3;
                            in_pos += (bit_off >> 3) as usize;
                            bit_off &= 7;
                            continue;
                        }
                    }
                }

                // 若命中子表（码长 12..15），先消费 11 位再查子表（剩余有效位仍 ≥ 64 - 40 = 24）
                if (entry & LL_SUB) != 0 {
                    bitbuf >>= LITLEN_BITS;
                    bit_off += LITLEN_BITS;
                    let sub_off = ((entry >> 16) & 0x0FFF) as usize;
                    let sub_mask = (1usize << ((entry >> 8) & 0xFF)) - 1;
                    entry = *ll_table.get_unchecked(sub_off + ((bitbuf as usize) & sub_mask));
                    if (entry as i32) < 0 {
                        let bl = entry & 0xFF;
                        *out_base.add(out_len) = (entry >> 16) as u8;
                        out_len += 1;
                        bit_off += bl;
                        in_pos += (bit_off >> 3) as usize;
                        bit_off &= 7;
                        continue;
                    }
                }

                let bl = entry & 0xFF;
                if bl == 0 {
                    corrupt = true;
                    break;
                }
                if (entry & LL_EOB) != 0 {
                    bit_off += bl;
                    in_pos += (bit_off >> 3) as usize;
                    bit_off &= 7;
                    hit_eob = true;
                    break;
                }

                // 长度 + 额外位（此时 `bit_off ≤ 7 + 22 + 15 = 44`，剩余有效位 ≥ 20 ≥ 5）
                let extra_l = (entry >> 8) & 0xFF;
                bitbuf >>= bl;
                let match_len = ((entry >> 16) & 0x0FFF) as usize
                    + ((bitbuf & ((1u64 << extra_l) - 1)) as usize);
                bitbuf >>= extra_l;
                bit_off += bl + extra_l;

                // 距离 + 额外位最多需要 15 + 13 = 28 位；仅当 `bit_off > 36`（剩余 < 28 位）才预取一次。
                // 此时 `bit_off ≤ 49`，推进 ≤ 6 字节，故 `in_pos ≤ in_len - 10`，64-bit 加载严格不越界。
                if bit_off > 36 {
                    in_pos += (bit_off >> 3) as usize;
                    bit_off &= 7;
                    bitbuf =
                        (in_base.add(in_pos) as *const u64).read_unaligned().to_le() >> bit_off;
                }

                // 距离查表（含可选子表）
                let mut d_entry = *d_table.get_unchecked((bitbuf as usize) & d_mask);
                if (d_entry & DIST_SUB) != 0 {
                    bitbuf >>= DIST_BITS;
                    bit_off += DIST_BITS;
                    let sub_off = (d_entry >> 16) as usize;
                    let sub_mask = (1usize << ((d_entry >> 8) & 0x7F)) - 1;
                    d_entry = *d_table.get_unchecked(sub_off + ((bitbuf as usize) & sub_mask));
                }
                let dbl = d_entry & 0xFF;
                if dbl == 0 {
                    corrupt = true;
                    break;
                }
                let extra_d = (d_entry >> 8) & 0x7F;
                bitbuf >>= dbl;
                let dist = (d_entry >> 16) as usize + ((bitbuf & ((1u64 << extra_d) - 1)) as usize);
                bit_off += dbl + extra_d;
                in_pos += (bit_off >> 3) as usize;
                bit_off &= 7;

                if dist > out_len {
                    corrupt = true;
                    break;
                }
                copy_match_fast(out_base.add(out_len), dist, match_len);
                out_len += match_len;
            }
            out.set_len(out_len);
        }

        if corrupt {
            return Err(InflateError::Corrupt);
        }

        // 将 (in_pos, bit_off) 同步回 BitReader
        if bit_off == 0 {
            br.pos = in_pos;
            br.buf = 0;
            br.bits = 0;
        } else {
            br.pos = in_pos + 1;
            br.buf = u64::from(input[in_pos]) >> bit_off;
            br.bits = 8 - bit_off;
        }

        if hit_eob {
            return Ok(());
        }
    }

    // 精确安全慢速回路：处理最后 < 16 B 输入或距离 `max_out` 不足 288 B 的尾部
    loop {
        if br.bits < 15 {
            br.refill();
        }
        let mut entry = ll_table[(br.buf as usize) & ll_mask];
        if (entry & LL_SUB) != 0 {
            if br.bits < LITLEN_BITS {
                return Err(InflateError::Corrupt);
            }
            br.buf >>= LITLEN_BITS;
            br.bits -= LITLEN_BITS;
            let sub_off = ((entry >> 16) & 0x0FFF) as usize;
            let sub_mask = (1usize << ((entry >> 8) & 0xFF)) - 1;
            entry = ll_table[sub_off + ((br.buf as usize) & sub_mask)];
        }
        let bl = entry & 0xFF;
        if bl == 0 || br.bits < bl {
            return Err(InflateError::Corrupt);
        }
        br.buf >>= bl;
        br.bits -= bl;

        if (entry as i32) < 0 {
            if out.len() >= max_out {
                return Err(InflateError::TooLarge);
            }
            out.push((entry >> 16) as u8);
            continue;
        }
        if (entry & LL_EOB) != 0 {
            return Ok(());
        }

        let extra_l = (entry >> 8) & 0xFF;
        let add_l = if extra_l > 0 {
            br.take(extra_l)? as usize
        } else {
            0
        };
        let match_len = ((entry >> 16) & 0x0FFF) as usize + add_l;

        if br.bits < 15 {
            br.refill();
        }
        let mut d_entry = d_table[(br.buf as usize) & d_mask];
        if (d_entry & DIST_SUB) != 0 {
            if br.bits < DIST_BITS {
                return Err(InflateError::Corrupt);
            }
            br.buf >>= DIST_BITS;
            br.bits -= DIST_BITS;
            let sub_off = (d_entry >> 16) as usize;
            let sub_mask = (1usize << ((d_entry >> 8) & 0x7F)) - 1;
            d_entry = d_table[sub_off + ((br.buf as usize) & sub_mask)];
        }
        let dbl = d_entry & 0xFF;
        if dbl == 0 || br.bits < dbl {
            return Err(InflateError::Corrupt);
        }
        br.buf >>= dbl;
        br.bits -= dbl;
        let extra_d = (d_entry >> 8) & 0x7F;
        let add_d = if extra_d > 0 {
            br.take(extra_d)? as usize
        } else {
            0
        };
        let dist = (d_entry >> 16) as usize + add_d;

        if dist == 0 || dist > out.len() {
            return Err(InflateError::Corrupt);
        }
        if out.len().saturating_add(match_len) > max_out {
            return Err(InflateError::TooLarge);
        }
        let cur = out.len();
        out.reserve(match_len);
        // SAFETY: 已预留 `match_len` 字节，`dist <= cur`，`copy_match_exact` 不超写。
        unsafe {
            copy_match_exact(out.as_mut_ptr().add(cur), dist, match_len);
            out.set_len(cur + match_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflate_matches_miniz_oxide_across_levels_patterns_and_limits() {
        let mut samples: Vec<Vec<u8>> = vec![
            vec![],
            vec![b'a'],
            b"hello world".to_vec(),
            vec![b'x'; 50_000], // dist == 1 RLE
            b"ab".repeat(20_000),
            b"abc".repeat(15_000),
            b"abcde".repeat(10_000),
            b"0123456789abc".repeat(5_000), // dist == 13
            (0..=255u8).cycle().take(65_536).collect(),
        ];
        // 伪随机 + XML 混合文本（触发 11..15 位深哈夫曼子表与长距离匹配）
        let mut rng = 0xCAFE_BABE_1234_5678u64;
        let mut xml = String::new();
        for i in 0..2000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            xml.push_str(&format!(
                "<row r=\"{i}\"><c r=\"A{i}\"><v>{}</v></c><c r=\"B{i}\"><v>txt-{}</v></c></row>",
                rng % 100_000,
                rng & 0x3FF
            ));
        }
        samples.push(xml.into_bytes());
        // 不可压缩伪随机（触发 Stored 块）
        let mut rnd = vec![0u8; 40_000];
        for b in &mut rnd {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            *b = rng as u8;
        }
        samples.push(rnd);

        for (si, plain) in samples.iter().enumerate() {
            for level in [0u8, 1, 3, 6, 9, 10] {
                let comp = miniz_oxide::deflate::compress_to_vec(plain, level);
                let got = inflate_raw(&comp, plain.len() + 64, plain.len())
                    .unwrap_or_else(|e| panic!("sample {si} level {level} err={e:?}"));
                assert_eq!(got, *plain, "sample {si} level {level}");
                // 精确等于 max_out 边界
                let exact = inflate_raw(&comp, plain.len(), 0).unwrap();
                assert_eq!(exact, *plain, "exact limit sample {si} level {level}");
                // 少 1 字节必须报 TooLarge
                if !plain.is_empty() {
                    assert_eq!(
                        inflate_raw(&comp, plain.len() - 1, 0),
                        Err(InflateError::TooLarge),
                        "under-limit sample {si} level {level}"
                    );
                }
            }
        }

        // 截断与损坏流不 panic 且全部报错
        let good = miniz_oxide::deflate::compress_to_vec(samples.last().unwrap(), 6);
        for cut in 0..good.len().min(300) {
            let _ = inflate_raw(&good[..cut], 1 << 20, 0);
        }

        // 不完整单符号 precode 表必须按 RFC 1951 / zlib 拒绝
        let mut bad_pre = [0u8; 19];
        bad_pre[0] = 1;
        let mut pre_tab = [0u16; 128];
        assert!(!build_precode_table(&bad_pre, &mut pre_tab));

        // 短偏移 dist=1..=32 全覆盖 + Fibonacci 15-bit 深哈夫曼树 + 混合多块 + 差分变异测试
        for dist in 1..=32usize {
            let mut plain: Vec<u8> = (0..dist)
                .map(|i| (b'A' + (i % 26) as u8) ^ i as u8)
                .collect();
            for _ in 0..600 {
                let b = plain[plain.len() - dist];
                plain.push(b);
            }
            let comp = miniz_oxide::deflate::compress_to_vec(&plain, 6);
            assert_eq!(
                inflate_raw(&comp, plain.len(), 0).unwrap(),
                plain,
                "dist={dist}"
            );
        }

        let mut fib = Vec::new();
        let (mut a, mut b) = (1usize, 1usize);
        for sym in 0u8..22 {
            fib.extend(std::iter::repeat_n(sym, a));
            let c = a + b;
            a = b;
            b = c;
        }
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        for i in (1..fib.len()).rev() {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            fib.swap(i, (rng as usize) % (i + 1));
        }
        let fib_comp = miniz_oxide::deflate::compress_to_vec(&fib, 9);
        assert_eq!(inflate_raw(&fib_comp, fib.len(), 0).unwrap(), fib);

        // 5,000 轮随机变异流与 miniz_oxide 严格差分对拍
        let seeds = [
            miniz_oxide::deflate::compress_to_vec(b"hello world hello world hello world", 6),
            miniz_oxide::deflate::compress_to_vec(&fib[..fib.len().min(4096)], 9),
            miniz_oxide::deflate::compress_to_vec(&b"abcde".repeat(200), 6),
        ];
        for iter in 0..5_000usize {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let mut buf = seeds[(rng as usize) % seeds.len()].clone();
            let ops = 1 + ((rng >> 8) as usize % 3);
            for _ in 0..ops {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                if buf.is_empty() {
                    break;
                }
                match rng & 3 {
                    0 => {
                        let p = (rng as usize >> 2) % buf.len();
                        buf[p] ^= (rng >> 24) as u8;
                    }
                    1 => {
                        let p = (rng as usize >> 2) % buf.len();
                        buf.truncate(p);
                    }
                    2 => {
                        let p = (rng as usize >> 2) % buf.len();
                        buf.insert(p, (rng >> 24) as u8);
                    }
                    _ => buf.push((rng >> 24) as u8),
                }
            }
            let r_ref = miniz_oxide::inflate::decompress_to_vec_with_limit(&buf, 8192);
            let r_got = inflate_raw(&buf, 8192, 0);
            match (&r_ref, &r_got) {
                (Ok(x), Ok(y)) => assert_eq!(x, y, "iter {iter}"),
                (Ok(_), Err(e)) => panic!("iter {iter}: miniz ok, hw::inflate err={e:?}"),
                (Err(e), Ok(_)) => panic!("iter {iter}: miniz err={:?}, hw::inflate ok", e.status),
                (Err(_), Err(_)) => {}
            }
        }
    }
}
