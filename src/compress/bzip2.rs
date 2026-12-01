//! bzip2：哈夫曼 → 游程和 MTF → 反向 BWT → 第一层游程还原。支持串接的多个流。CRC 不验证。
//!
//! 硬件与算法加速：
//! - **10-bit 规范哈夫曼主表查表（Moffat & Turpin, CACM 1997）**：98%+ 符号单次查表即解，
//!   替代原先逐位 `take(1)` 循环；配合 64-bit MSB 位缓冲批量填充（单次加载 8 B）；
//! - **Zipf 分布局部性 MTF 栈数组**：BWT 输出高度集中于前 16 个槽位，使用 `[u8; 256]` 栈数组与
//!   `copy_within` 消除 `Vec::remove` + `Vec::insert` 双重移动开销。

use crate::Error;

const BLOCK_MAGIC: u64 = 0x3141_5926_5359;
const END_MAGIC: u64 = 0x1772_4538_5090;
const MAX_GROUP: usize = 6;
const MAX_ALPHA: usize = 258;
const GROUP_SIZE: usize = 50;
const FAST_BITS: u32 = 10;
const FAST_SIZE: usize = 1 << FAST_BITS;

fn bad(m: &str) -> Error {
    Error::Malformed(format!("bzip2: {m}"))
}

/// 64-bit 高位优先（MSB-first）位流缓冲：有效位始终左对齐于 `buf` 高 `n` 位。
struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
    buf: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline(always)]
    fn refill(&mut self) {
        if self.n <= 56 && self.pos + 8 <= self.b.len() {
            // SAFETY: `self.pos + 8 <= self.b.len()`。
            let word = unsafe {
                (self.b.as_ptr().add(self.pos) as *const u64)
                    .read_unaligned()
                    .to_be()
            };
            if self.n == 0 {
                self.buf = word;
                self.pos += 8;
                self.n = 64;
            } else {
                let bytes = ((64 - self.n) >> 3) as usize;
                let unused = 64 - (bytes as u32) * 8;
                let valid_word = word & (!0u64 << unused);
                self.buf |= valid_word >> self.n;
                self.pos += bytes;
                self.n += (bytes as u32) * 8;
            }
        } else {
            while self.n <= 56 && self.pos < self.b.len() {
                let v = u64::from(self.b[self.pos]);
                self.pos += 1;
                self.buf |= v << (56 - self.n);
                self.n += 8;
            }
        }
    }

    #[inline(always)]
    fn take(&mut self, count: u32) -> Result<u64, Error> {
        if count == 0 {
            return Ok(0);
        }
        if self.n < count {
            self.refill();
            if self.n < count {
                return Err(bad("truncated"));
            }
        }
        let out = self.buf >> (64 - count);
        self.buf <<= count;
        self.n -= count;
        Ok(out)
    }

    fn align(&mut self) {
        let drop = self.n & 7;
        self.buf <<= drop;
        self.n -= drop;
    }
}

pub(crate) fn decode(input: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    let mut bits = Bits {
        b: input,
        pos: 0,
        buf: 0,
        n: 0,
    };
    let mut out = Vec::new();
    loop {
        if bits.take(8)? != u64::from(b'B')
            || bits.take(8)? != u64::from(b'Z')
            || bits.take(8)? != u64::from(b'h')
        {
            return Err(bad("wrong signature"));
        }
        let level = bits.take(8)?;
        if !(u64::from(b'1')..=u64::from(b'9')).contains(&level) {
            return Err(bad("wrong block size"));
        }
        let block_max = (level - u64::from(b'0')) as usize * 100_000;
        loop {
            match bits.take(48)? {
                BLOCK_MAGIC => block(&mut bits, block_max, &mut out, limit)?,
                END_MAGIC => break,
                _ => return Err(bad("wrong block marker")),
            }
        }
        bits.take(32)?; // 整个流的 CRC
        bits.align();
        if bits.n == 0 && bits.pos >= input.len() {
            return Ok(out);
        }
    }
}

fn block(bits: &mut Bits<'_>, max: usize, out: &mut Vec<u8>, limit: usize) -> Result<(), Error> {
    bits.take(32)?; // 块 CRC
    if bits.take(1)? != 0 {
        return Err(Error::Unsupported("randomised bzip2 block".into()));
    }
    let orig = bits.take(24)? as usize;
    let used_groups = bits.take(16)?;
    let mut mtf = [0u8; 256];
    let mut sym_count = 0usize;
    for i in 0..16u32 {
        if used_groups & (0x8000 >> i) != 0 {
            let set = bits.take(16)?;
            for j in 0..16u32 {
                if set & (0x8000 >> j) != 0 {
                    mtf[sym_count] = (i * 16 + j) as u8;
                    sym_count += 1;
                }
            }
        }
    }
    if sym_count == 0 {
        return Err(bad("no symbols"));
    }
    let alpha = sym_count + 2;
    let groups = bits.take(3)? as usize;
    if !(2..=MAX_GROUP).contains(&groups) {
        return Err(bad("wrong table count"));
    }
    let selector_count = bits.take(15)? as usize;
    if selector_count == 0 {
        return Err(bad("no selectors"));
    }
    let mut order = [0u8; MAX_GROUP];
    for (i, slot) in order.iter_mut().enumerate().take(groups) {
        *slot = i as u8;
    }
    let mut selectors = Vec::with_capacity(selector_count);
    for _ in 0..selector_count {
        let mut j = 0usize;
        while bits.take(1)? == 1 {
            j += 1;
            if j >= groups {
                return Err(bad("wrong selector"));
            }
        }
        let v = order[j];
        order.copy_within(0..j, 1);
        order[0] = v;
        selectors.push(v);
    }
    let mut tables = Vec::with_capacity(groups);
    for _ in 0..groups {
        tables.push(Table::read(bits, alpha)?);
    }

    // 哈夫曼 → MTF + RUNA/RUNB
    let mut tt: Vec<u32> = Vec::with_capacity(max.min(1 << 20));
    let mut counts = [0u32; 256];
    let end = alpha - 1;
    let (mut run, mut run_bit) = (0usize, 0u32);
    let (mut sel, mut left) = (0usize, 0usize);
    let mut table = &tables[0];
    loop {
        if left == 0 {
            let s = *selectors.get(sel).ok_or_else(|| bad("out of selectors"))?;
            table = &tables[usize::from(s)];
            sel += 1;
            left = GROUP_SIZE;
        }
        left -= 1;
        let sym = table.decode(bits)?;
        if sym <= 1 {
            if run_bit > 24 {
                return Err(bad("run too long"));
            }
            run += (sym + 1) << run_bit;
            run_bit += 1;
            continue;
        }
        if run > 0 {
            if tt.len() + run > max {
                return Err(bad("block too long"));
            }
            let v = mtf[0];
            counts[usize::from(v)] += run as u32;
            tt.resize(tt.len() + run, u32::from(v));
            run = 0;
            run_bit = 0;
        }
        if sym == end {
            break;
        }
        if tt.len() >= max {
            return Err(bad("block too long"));
        }
        let at = sym - 1;
        if at >= sym_count {
            return Err(bad("wrong symbol"));
        }
        let v = mtf[at];
        mtf.copy_within(0..at, 1);
        mtf[0] = v;
        counts[usize::from(v)] += 1;
        tt.push(u32::from(v));
    }
    if tt.is_empty() {
        return Ok(());
    }
    if orig >= tt.len() {
        return Err(bad("wrong origin pointer"));
    }

    // 反向 BWT：高 24 位存下一项下标
    let mut starts = [0u32; 256];
    let mut sum = 0u32;
    for (s, c) in starts.iter_mut().zip(&counts) {
        *s = sum;
        sum += *c;
    }
    let tt_len = tt.len();
    for i in 0..tt_len {
        let b = (tt[i] & 0xFF) as usize;
        let at = starts[b] as usize;
        starts[b] += 1;
        tt[at] |= (i as u32) << 8;
    }

    // 第一层游程：连续 4 个相同字节后跟一个重复次数
    let mut pos = tt[orig] >> 8;
    let mut prev: u16 = 0xFFFF; // 哨兵：尚无前一个字节
    let mut same = 0u32;
    let reserve_est = tt_len.min(limit.saturating_sub(out.len()));
    out.reserve(reserve_est);
    let tt_slice = tt.as_slice();
    for _ in 0..tt_len {
        let entry = tt_slice[pos as usize];
        let b = (entry & 0xFF) as u8;
        pos = entry >> 8;
        if same == 4 {
            let n = usize::from(b);
            if out.len().saturating_add(n) > limit {
                return Err(Error::TooLarge("decompressed size"));
            }
            let last = (prev & 0xFF) as u8;
            out.resize(out.len() + n, last);
            same = 0;
            prev = 0xFFFF;
            continue;
        }
        same = if prev == u16::from(b) { same + 1 } else { 1 };
        prev = u16::from(b);
        if out.len() >= limit {
            return Err(Error::TooLarge("decompressed size"));
        }
        out.push(b);
    }
    Ok(())
}

/// 10-bit 主表 + 规范溢出表的 bzip2 哈夫曼解码器。
struct Table {
    /// 主表项：`(sym << 5) | len`（`len == 0` 表示长于 10 位，落入规范慢路径）。
    fast: [u16; FAST_SIZE],
    min_len: u32,
    limit: [i32; 22],
    base: [i32; 22],
    perm: Vec<u16>,
}

impl Table {
    fn read(bits: &mut Bits<'_>, alpha: usize) -> Result<Table, Error> {
        let mut lengths = [0u32; MAX_ALPHA];
        let mut cur = bits.take(5)? as i32;
        for l in lengths.iter_mut().take(alpha) {
            loop {
                if !(1..=20).contains(&cur) {
                    return Err(bad("wrong code length"));
                }
                if bits.take(1)? == 0 {
                    break;
                }
                cur += if bits.take(1)? == 0 { 1 } else { -1 };
            }
            *l = cur as u32;
        }
        let used = &lengths[..alpha];
        let min_len = used.iter().copied().min().unwrap_or(1);
        let max_len = used.iter().copied().max().unwrap_or(1);
        let mut perm = Vec::with_capacity(alpha);
        for len in min_len..=max_len {
            for (s, &l) in used.iter().enumerate() {
                if l == len {
                    perm.push(s as u16);
                }
            }
        }
        let mut count = [0i32; 22];
        for &l in used {
            count[l as usize] += 1;
        }
        let (mut limit, mut base) = ([i32::MAX; 22], [0i32; 22]);
        let mut fast = [0u16; FAST_SIZE];
        let (mut code, mut index) = (0i32, 0i32);
        for len in min_len..=max_len {
            let l = len as usize;
            let start_code = code;
            let start_idx = index;
            base[l] = index - code;
            code += count[l];
            index += count[l];
            limit[l] = code - 1;
            if len <= FAST_BITS {
                let shift = FAST_BITS - len;
                let span = 1usize << shift;
                for k in 0..count[l] {
                    let sym = perm[(start_idx + k) as usize];
                    let entry = (sym << 5) | (len as u16);
                    let base_slot = ((start_code + k) as usize) << shift;
                    if base_slot + span <= FAST_SIZE {
                        fast[base_slot..base_slot + span].fill(entry);
                    }
                }
            }
            code <<= 1;
        }
        Ok(Table {
            fast,
            min_len,
            limit,
            base,
            perm,
        })
    }

    #[inline(always)]
    fn decode(&self, bits: &mut Bits<'_>) -> Result<usize, Error> {
        if bits.n < 20 {
            bits.refill();
        }
        let idx = (bits.buf >> (64 - FAST_BITS)) as usize;
        let entry = self.fast[idx];
        let flen = u32::from(entry & 0x1F);
        if flen != 0 && bits.n >= flen {
            bits.buf <<= flen;
            bits.n -= flen;
            return Ok(usize::from(entry >> 5));
        }
        self.decode_slow(bits)
    }

    #[cold]
    fn decode_slow(&self, bits: &mut Bits<'_>) -> Result<usize, Error> {
        let mut len = self.min_len;
        let mut code = bits.take(len)? as i32;
        loop {
            if len > 20 {
                return Err(bad("wrong code"));
            }
            if code <= self.limit[len as usize] {
                let at = code + self.base[len as usize];
                return self
                    .perm
                    .get(at as usize)
                    .map(|&s| usize::from(s))
                    .ok_or_else(|| bad("wrong code"));
            }
            code = code << 1 | bits.take(1)? as i32;
            len += 1;
        }
    }
}
