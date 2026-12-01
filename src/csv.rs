//! CSV（RFC 4180）转 Markdown 表格，第一行当表头。
//!
//! 照 RFC 4180 解析引号字段（`""` 是一个引号，引号里可以有分隔符和换行），行尾 CRLF、LF、CR 都认；
//! 不规范的写法（未加引号的字段里出现引号）按字面保留，不报错。编码：有 BOM 按 BOM，
//! 合法 UTF-8 按 UTF-8（Keiser–Lemire SIMD 校验），否则按 Windows-1252；知道字符集（HTTP 头、
//! 探测器）的调用方先自己解码，再走 [`convert_text`]。分隔符在逗号、分号、制表符、竖线里按前几十行判断。
//!
//! 硬件加速架构：
//! - 64 字节 SIMD 结构位图扫描器（[`crate::hw::scan::csv_masks_64`]），每 64 B 仅加载一次，
//!   以 `tzcnt` 跳过字段与引号，消除逐字段 `memchr3` 调用开销；
//! - 普通字段与不含 `""` 的引号字段均零拷贝切片借用，直接送入融合单遍 [`Grid::push_escaped_cell`]，
//!   彻底消除 `fields` / `escaped` 两份中间缓冲区拷贝。

use crate::hw::{scan, utf8};
use crate::md::Grid;
use crate::{Converted, Error, Options, check_deadline};

pub(crate) fn convert(bytes: &[u8], opts: &Options<'_>) -> Result<Converted, Error> {
    convert_text(&decode(bytes), opts)
}

#[derive(Clone, Copy)]
enum FieldRef {
    /// 经 64 B 位图恒等条件证实无需任何转义或空白归一化的原切片（O(1) 零扫描直拷）。
    Identity(usize, usize),
    /// 直接借用原始输入 `&text[start..end]`（零拷贝，需经 `push_escaped_cell`）。
    Slice(usize, usize),
    /// 含 `""` 转义引号的字段，存于行复用的 `scratch` 缓冲中。
    Scratch(usize, usize),
}

impl FieldRef {
    #[cfg(test)]
    #[inline(always)]
    fn as_str<'a>(self, text: &'a str, scratch: &'a str) -> &'a str {
        match self {
            FieldRef::Identity(a, b) | FieldRef::Slice(a, b) => &text[a..b],
            FieldRef::Scratch(a, b) => &scratch[a..b],
        }
    }

    #[inline(always)]
    fn len(self) -> usize {
        match self {
            FieldRef::Identity(a, b) | FieldRef::Slice(a, b) | FieldRef::Scratch(a, b) => b - a,
        }
    }
}

/// 已经解码成 UTF-8 的 CSV。
pub(crate) fn convert_text(text: &str, opts: &Options<'_>) -> Result<Converted, Error> {
    let delim = sniff(text);
    let mut out = Converted::default();
    let max_cols = opts.limits.max_columns;
    let mut cell_budget = opts.limits.max_cells;

    let mut grid = Grid::default();
    let est_text = text
        .len()
        .min(crate::budget::left().saturating_add(crate::budget::BATCH));
    let est_rows = (est_text / 48).min(cell_budget).min(1 << 20);
    grid.reserve(
        est_text,
        (est_rows * 4).min(cell_budget).min(2 << 20),
        est_rows,
    );

    let mut scanner = CsvScanner::new(text, delim as u8);
    let mut spans: Vec<FieldRef> = Vec::with_capacity(32);
    let mut scratch = String::new();
    let mut wide = false;
    let mut unbilled = 0usize;
    let mut empty_tail = 0usize;
    let mut i = 0usize;

    while let Some(row_bytes) = scanner.next_row(&mut spans, &mut scratch) {
        if i % 4096 == 4095 {
            check_deadline(opts)?;
        }
        i += 1;
        unbilled += row_bytes;
        if unbilled >= crate::budget::BATCH && !crate::budget::spend(std::mem::take(&mut unbilled))
        {
            break;
        }
        let mut n = spans.len();
        if n > max_cols {
            n = max_cols;
            wide = true;
        }
        if n > cell_budget {
            out.warnings.push(format!(
                "cells_truncated: CSV truncated at the cell limit ({} cells)",
                opts.limits.max_cells
            ));
            break;
        }
        cell_budget -= n;
        let mut empty = true;
        for &sp in &spans[..n] {
            match sp {
                FieldRef::Identity(a, b) => {
                    empty = false;
                    grid.push_raw_cell(&text[a..b]);
                }
                FieldRef::Slice(a, b) => {
                    let field = &text[a..b];
                    if field.is_empty() {
                        grid.push_empty_cells(1);
                    } else {
                        empty = false;
                        grid.push_escaped_cell(field);
                    }
                }
                FieldRef::Scratch(a, b) => {
                    let field = &scratch[a..b];
                    if field.is_empty() {
                        grid.push_empty_cells(1);
                    } else {
                        empty = false;
                        grid.push_escaped_cell(field);
                    }
                }
            }
        }
        grid.end_row();
        empty_tail = if empty { empty_tail + 1 } else { 0 };
    }
    grid.truncate_rows(grid.rows() - empty_tail);
    if wide {
        out.warnings.push(format!(
            "columns_dropped: columns beyond {max_cols} were dropped"
        ));
    }
    out.parts = grid.rows();
    out.markdown = if grid.rows() == 0 {
        String::new()
    } else {
        grid.render_bounded(opts.limits.max_output_bytes)
    };
    Ok(out)
}

fn decode(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => utf8::from_utf8_lossy(rest),
        [0xFF, 0xFE, ..] | [0xFE, 0xFF, ..] => crate::decode_utf_bom(bytes),
        _ => match utf8::from_utf8(bytes) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => Cow::Owned(bytes.iter().map(|&b| windows_1252(b)).collect()),
        },
    }
}

/// Windows-1252（WHATWG Encoding 标准的表）：0x80–0x9F 是印刷符号，其余字节和 Latin-1 相同；
/// 标准里没定义的 0x81、0x8D、0x8F、0x90、0x9D 按同值的 C1 控制字符。
fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž',
        '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}',
        'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[usize::from(b - 0x80)],
        _ => char::from(b),
    }
}

/// 在前 50 条记录里，哪个候选分隔符让每行字段数最一致（且多于 1 列）。都不像时用逗号。
fn sniff(text: &str) -> char {
    let mut best = (',', 0usize, 0usize);
    let mut counts = [0usize; 50];
    for d in [',', ';', '\t', '|'] {
        let mut scanner = CsvScanner::new(text, d as u8);
        let mut n_rows = 0usize;
        while n_rows < 50 {
            let Some(cols) = scanner.next_row_col_count() else {
                break;
            };
            counts[n_rows] = cols;
            n_rows += 1;
        }
        if n_rows == 0 {
            continue;
        }
        let slice = &counts[..n_rows];
        let mode = mode(slice);
        if mode < 2 {
            continue;
        }
        let agree = slice.iter().filter(|&&c| c == mode).count();
        if (agree, mode) > (best.1, best.2) {
            best = (d, agree, mode);
        }
    }
    best.0
}

fn mode(v: &[usize]) -> usize {
    let mut sorted = v.to_vec();
    sorted.sort_unstable();
    let mut best = (0, 0);
    let mut i = 0;
    while i < sorted.len() {
        let j = sorted[i..].iter().take_while(|&&x| x == sorted[i]).count();
        if j > best.1 {
            best = (sorted[i], j);
        }
        i += j;
    }
    best.0
}

/// 64 字节双窗口 SIMD 缓存的 RFC 4180 CSV 扫描器：
/// 同时缓存当前与上一个 64 B 块的 `hard`/`space` 位图，从而对跨 64 B 边界的常见短字段
/// 同样以 O(1) 位运算证明单元格恒等条件，彻底消除每字段的字节级扫描。
struct CsvScanner<'a> {
    b: &'a [u8],
    pos: usize,
    delim: u8,
    blk_start: usize,
    struct_mask: u64,
    quote_mask: u64,
    hard_mask: u64,
    space_mask: u64,
    prev_blk_start: usize,
    prev_hard_mask: u64,
    prev_space_mask: u64,
}

impl<'a> CsvScanner<'a> {
    #[inline]
    fn new(s: &'a str, delim: u8) -> Self {
        Self {
            b: s.as_bytes(),
            pos: 0,
            delim,
            blk_start: usize::MAX,
            struct_mask: 0,
            quote_mask: 0,
            hard_mask: 0,
            space_mask: 0,
            prev_blk_start: usize::MAX,
            prev_hard_mask: 0,
            prev_space_mask: 0,
        }
    }

    #[inline(always)]
    fn load_block(&mut self, aligned_start: usize) {
        self.prev_blk_start = self.blk_start;
        self.prev_hard_mask = self.hard_mask;
        self.prev_space_mask = self.space_mask;
        self.blk_start = aligned_start;
        // SAFETY: 调用方保证 `aligned_start + 64 <= self.b.len()`。
        let chunk: &[u8; 64] = unsafe { &*(self.b.as_ptr().add(aligned_start) as *const [u8; 64]) };
        let m = scan::csv_masks_64(chunk, self.delim);
        self.struct_mask = m.delim | m.lf | m.cr;
        self.quote_mask = m.quote;
        self.hard_mask = m.hard;
        self.space_mask = m.space;
    }

    /// O(1) 位图判定 `[start..end)` 是否满足单元格恒等条件（无硬特殊字节、无首尾空格、无连续双空格）。
    #[inline(always)]
    fn classify_slice(&self, start: usize, end: usize) -> FieldRef {
        #[inline(always)]
        fn is_identity_in_block(hard: u64, space: u64, lo: usize, len: usize) -> bool {
            let fmask = if len == 64 {
                !0u64
            } else {
                ((1u64 << len) - 1) << lo
            };
            if (hard & fmask) != 0 {
                return false;
            }
            let sp = space & fmask;
            sp == 0
                || ((sp & (1u64 << lo)) == 0
                    && (sp & (1u64 << (lo + len - 1))) == 0
                    && (sp & (sp >> 1)) == 0)
        }

        if start == end {
            return FieldRef::Slice(start, end);
        }
        let bs = self.blk_start;
        if bs != usize::MAX && end <= bs + 64 {
            if start >= bs {
                if is_identity_in_block(self.hard_mask, self.space_mask, start - bs, end - start) {
                    return FieldRef::Identity(start, end);
                }
            } else {
                let pbs = self.prev_blk_start;
                if pbs != usize::MAX && start >= pbs {
                    if end <= pbs + 64 {
                        if is_identity_in_block(
                            self.prev_hard_mask,
                            self.prev_space_mask,
                            start - pbs,
                            end - start,
                        ) {
                            return FieldRef::Identity(start, end);
                        }
                    } else if pbs + 64 == bs {
                        // 严格跨越 `prev` ([pbs..bs)) 与 `cur` ([bs..bs+64))，故 `len2 = end - bs >= 1`
                        let lo1 = start - pbs;
                        let m1 = !0u64 << lo1;
                        let len2 = end - bs;
                        let m2 = if len2 == 64 {
                            !0u64
                        } else {
                            (1u64 << len2) - 1
                        };
                        if ((self.prev_hard_mask & m1) | (self.hard_mask & m2)) == 0 {
                            let sp1 = self.prev_space_mask & m1;
                            let sp2 = self.space_mask & m2;
                            if (sp1 | sp2) == 0
                                || ((sp1 & (1u64 << lo1)) == 0
                                    && (sp2 & (1u64 << (len2 - 1))) == 0
                                    && (sp1 & (sp1 >> 1)) == 0
                                    && (sp2 & (sp2 >> 1)) == 0
                                    && ((sp1 >> 63) & sp2) == 0)
                            {
                                return FieldRef::Identity(start, end);
                            }
                        }
                    }
                }
            }
        }
        FieldRef::Slice(start, end)
    }

    /// 从 `from` 起查找下一个 `delim`、`'\n'` 或 `'\r'`。
    #[inline(always)]
    fn find_struct(&mut self, mut from: usize) -> Option<usize> {
        let len = self.b.len();
        // 先命中已缓存的 64 B 块（绝大多数连续字段在同一 64 B 内，仅 2-3 条指令）
        if self.blk_start != usize::MAX && from >= self.blk_start && from < self.blk_start + 64 {
            let off = from - self.blk_start;
            let rem = self.struct_mask >> off;
            if rem != 0 {
                return Some(from + rem.trailing_zeros() as usize);
            }
            from = self.blk_start + 64;
        }
        while from + 64 <= len {
            self.load_block(from);
            if self.struct_mask != 0 {
                return Some(from + self.struct_mask.trailing_zeros() as usize);
            }
            from += 64;
        }
        if from < len {
            return memchr::memchr3(self.delim, b'\n', b'\r', &self.b[from..]).map(|k| from + k);
        }
        None
    }

    /// 从 `from` 起查找下一个 `"`。
    #[inline(always)]
    fn find_quote(&mut self, mut from: usize) -> Option<usize> {
        let len = self.b.len();
        if self.blk_start != usize::MAX && from >= self.blk_start && from < self.blk_start + 64 {
            let off = from - self.blk_start;
            let rem = self.quote_mask >> off;
            if rem != 0 {
                return Some(from + rem.trailing_zeros() as usize);
            }
            from = self.blk_start + 64;
        }
        while from + 64 <= len {
            self.load_block(from);
            if self.quote_mask != 0 {
                return Some(from + self.quote_mask.trailing_zeros() as usize);
            }
            from += 64;
        }
        if from < len {
            return memchr::memchr(b'"', &self.b[from..]).map(|k| from + k);
        }
        None
    }

    /// 零分配扫描下一条记录，返回该行所有字段未转义长度之和（无更多记录时返回 `None`）。
    fn next_row(&mut self, spans: &mut Vec<FieldRef>, scratch: &mut String) -> Option<usize> {
        spans.clear();
        scratch.clear();
        let len = self.b.len();
        if self.pos >= len {
            return None;
        }
        let b = self.b;
        let delim = self.delim;
        let mut i = self.pos;
        let mut row_bytes = 0usize;

        // SAFETY: `self.b` 源自 `&str`，所有分隔符/引号/换行均为 ASCII，故所有切片边界均为合法 UTF-8 字符边界。
        let text = unsafe { std::str::from_utf8_unchecked(b) };

        loop {
            if i >= len {
                spans.push(FieldRef::Slice(i, i));
                self.pos = len;
                return Some(row_bytes);
            }
            if b[i] == b'"' {
                // RFC 4180 引号字段：`""` 表示字面引号；容忍闭合引号后直接紧跟字符（如 `"a"b,c`）
                let inner_start = i + 1;
                i = inner_start;
                let mut cur_scratch_start: Option<usize> = None;
                let mut seg_end = inner_start;
                loop {
                    match self.find_quote(i) {
                        None => {
                            if let Some(ss) = cur_scratch_start {
                                scratch.push_str(&text[i..len]);
                                let fr = FieldRef::Scratch(ss, scratch.len());
                                row_bytes += fr.len();
                                spans.push(fr);
                            } else {
                                let fr = FieldRef::Slice(inner_start, len);
                                row_bytes += fr.len();
                                spans.push(fr);
                            }
                            self.pos = len;
                            return Some(row_bytes);
                        }
                        Some(q) => {
                            if b.get(q + 1) == Some(&b'"') {
                                let ss = *cur_scratch_start.get_or_insert(scratch.len());
                                let _ = ss;
                                scratch.push_str(&text[i..q]);
                                scratch.push('"');
                                i = q + 2;
                            } else {
                                if cur_scratch_start.is_some() {
                                    scratch.push_str(&text[i..q]);
                                } else {
                                    seg_end = q;
                                }
                                i = q + 1;
                                break;
                            }
                        }
                    }
                }
                // 闭合引号后正常紧跟分隔符/换行/EOF；若有尾随非分隔符字符（宽容模式）则拼入 scratch
                if i < len {
                    let next_b = b[i];
                    if next_b == delim {
                        let fr = match cur_scratch_start {
                            Some(ss) => FieldRef::Scratch(ss, scratch.len()),
                            None => self.classify_slice(inner_start, seg_end),
                        };
                        row_bytes += fr.len();
                        spans.push(fr);
                        i += 1;
                        continue;
                    }
                    if next_b == b'\n' || next_b == b'\r' {
                        let fr = match cur_scratch_start {
                            Some(ss) => FieldRef::Scratch(ss, scratch.len()),
                            None => self.classify_slice(inner_start, seg_end),
                        };
                        row_bytes += fr.len();
                        spans.push(fr);
                        i += 1;
                        if next_b == b'\r' && b.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                        self.pos = i;
                        return Some(row_bytes);
                    }
                    // 罕见宽容情形：闭合引号后紧跟普通文字（例 `"a"b,c`）
                    let ss = match cur_scratch_start {
                        Some(ss) => ss,
                        None => {
                            let s0 = scratch.len();
                            scratch.push_str(&text[inner_start..seg_end]);
                            s0
                        }
                    };
                    match self.find_struct(i) {
                        None => {
                            scratch.push_str(&text[i..len]);
                            let fr = FieldRef::Scratch(ss, scratch.len());
                            row_bytes += fr.len();
                            spans.push(fr);
                            self.pos = len;
                            return Some(row_bytes);
                        }
                        Some(hit) => {
                            scratch.push_str(&text[i..hit]);
                            let fr = FieldRef::Scratch(ss, scratch.len());
                            row_bytes += fr.len();
                            spans.push(fr);
                            let c = b[hit];
                            i = hit + 1;
                            if c == delim {
                                continue;
                            }
                            if c == b'\r' && b.get(i) == Some(&b'\n') {
                                i += 1;
                            }
                            self.pos = i;
                            return Some(row_bytes);
                        }
                    }
                } else {
                    let fr = match cur_scratch_start {
                        Some(ss) => FieldRef::Scratch(ss, scratch.len()),
                        None => FieldRef::Slice(inner_start, seg_end),
                    };
                    row_bytes += fr.len();
                    spans.push(fr);
                    self.pos = len;
                    return Some(row_bytes);
                }
            } else {
                // 未加引号字段：直接跳至下一个 delim / LF / CR（内部引号按字面保留）
                let start = i;
                match self.find_struct(i) {
                    None => {
                        let fr = self.classify_slice(start, len);
                        row_bytes += fr.len();
                        spans.push(fr);
                        self.pos = len;
                        return Some(row_bytes);
                    }
                    Some(hit) => {
                        let fr = self.classify_slice(start, hit);
                        row_bytes += fr.len();
                        spans.push(fr);
                        let c = b[hit];
                        i = hit + 1;
                        if c == delim {
                            continue;
                        }
                        if c == b'\r' && b.get(i) == Some(&b'\n') {
                            i += 1;
                        }
                        self.pos = i;
                        return Some(row_bytes);
                    }
                }
            }
        }
    }

    /// 供 `sniff()` 使用的纯列数统计快路径（零分配、不构造任何切片或字符串）。
    fn next_row_col_count(&mut self) -> Option<usize> {
        let len = self.b.len();
        if self.pos >= len {
            return None;
        }
        let b = self.b;
        let delim = self.delim;
        let mut i = self.pos;
        let mut cols = 0usize;
        loop {
            cols += 1;
            if i >= len {
                self.pos = len;
                return Some(cols);
            }
            if b[i] == b'"' {
                i += 1;
                loop {
                    match self.find_quote(i) {
                        None => {
                            self.pos = len;
                            return Some(cols);
                        }
                        Some(q) => {
                            if b.get(q + 1) == Some(&b'"') {
                                i = q + 2;
                            } else {
                                i = q + 1;
                                break;
                            }
                        }
                    }
                }
            }
            match self.find_struct(i) {
                None => {
                    self.pos = len;
                    return Some(cols);
                }
                Some(hit) => {
                    let c = b[hit];
                    i = hit + 1;
                    if c == delim {
                        continue;
                    }
                    if c == b'\r' && b.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                    self.pos = i;
                    return Some(cols);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧的逐字符解析，作为 64 B SIMD 扫描器的参照。
    fn records_reference(s: &str, delim: char) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < s.len() {
            let mut row = Vec::new();
            let mut field = String::new();
            let mut chars = s[pos..].char_indices().peekable();
            let mut quoted = false;
            let mut at_start = true;
            let mut consumed = s.len() - pos;
            while let Some((i, c)) = chars.next() {
                if quoted {
                    if c == '"' {
                        if chars.peek().is_some_and(|(_, n)| *n == '"') {
                            field.push('"');
                            chars.next();
                        } else {
                            quoted = false;
                        }
                    } else {
                        field.push(c);
                    }
                    continue;
                }
                match c {
                    '"' if at_start => {
                        quoted = true;
                        at_start = false;
                    }
                    c if c == delim => {
                        row.push(std::mem::take(&mut field));
                        at_start = true;
                    }
                    '\r' | '\n' => {
                        let mut end = i + 1;
                        if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                            end += 1;
                        }
                        consumed = end;
                        break;
                    }
                    c => {
                        field.push(c);
                        at_start = false;
                    }
                }
            }
            row.push(field);
            pos += consumed;
            out.push(row);
        }
        out
    }

    #[test]
    fn byte_run_parser_matches_the_char_by_char_one() {
        for text in crate::md::tests::tricky_strings(20_000) {
            for d in [',', ';', '\t', '|'] {
                let mut r = CsvScanner::new(&text, d as u8);
                let (mut spans, mut scratch) = (Vec::new(), String::new());
                let mut got = Vec::new();
                while r.next_row(&mut spans, &mut scratch).is_some() {
                    got.push(
                        spans
                            .iter()
                            .map(|sp| sp.as_str(&text, &scratch).to_string())
                            .collect::<Vec<_>>(),
                    );
                }
                assert_eq!(got, records_reference(&text, d), "{text:?} {d:?}");
            }
        }
    }

    fn md(s: &[u8]) -> String {
        convert(s, &Options::default()).unwrap().markdown
    }

    #[test]
    fn rfc4180_quotes_newlines_and_line_endings() {
        assert_eq!(
            md(b"a,b\r\n\"x, y\",\"he said \"\"hi\"\"\"\r\n\"multi\nline\",3\r\n"),
            "| a | b |\n| --- | --- |\n| x, y | he said \"hi\" |\n| multi<br>line | 3 |\n"
        );
        assert_eq!(md(b"a,b\rc,d\r"), "| a | b |\n| --- | --- |\n| c | d |\n");
        assert_eq!(
            md(b"a,b\n1\n2,3,4\n"),
            "| a | b |  |\n| --- | --- | --- |\n| 1 |  |  |\n| 2 | 3 | 4 |\n"
        );
        assert_eq!(md(b""), "");
    }

    #[test]
    fn sniffs_delimiters_and_encodings() {
        assert_eq!(
            md(b"name;price\nTea;1,50\nCake;2,00\n"),
            "| name | price |\n| --- | --- |\n| Tea | 1,50 |\n| Cake | 2,00 |\n"
        );
        assert_eq!(md(b"a\tb\n1\t2\n"), "| a | b |\n| --- | --- |\n| 1 | 2 |\n");
        assert_eq!(
            md(b"\xEF\xBB\xBFcaf\xC3\xA9,x\n"),
            "| café | x |\n| --- | --- |\n"
        );
        assert_eq!(md(b"caf\xE9,x\n"), "| café | x |\n| --- | --- |\n");
        assert_eq!(
            md(b"\x93q\x94 \x80\x81,x\n"),
            "| \u{201C}q\u{201D} \u{20AC}\u{81} | x |\n| --- | --- |\n"
        );
        assert_eq!(
            md(b"a|b,c\n1|2,3\n"),
            "| a\\|b | c |\n| --- | --- |\n| 1\\|2 | 3 |\n"
        );
    }

    #[test]
    fn huge_csvs_are_capped() {
        let big: String = (0..1000).map(|i| format!("{i},{i}\n")).collect();
        let opts = Options {
            limits: crate::Limits {
                max_cells: 100,
                ..Default::default()
            },
            ..Default::default()
        };
        let got = convert(big.as_bytes(), &opts).unwrap();
        assert_eq!(got.parts, 50);
        assert!(!got.warnings.is_empty());
    }

    #[test]
    fn the_rendered_table_is_capped_even_when_the_cells_fit() {
        let csv = "h\n".to_string() + &"x\n".repeat(30_000);
        let opts = Options {
            limits: crate::Limits {
                max_output_bytes: 64 << 10,
                ..crate::Limits::default()
            },
            ..Options::default()
        };
        let got = crate::convert(csv.as_bytes(), crate::Format::Csv, &opts).unwrap();
        assert!(got.markdown.len() <= 64 << 10, "{}", got.markdown.len());
        assert!(got.markdown.ends_with("| x |\n"), "cut at a row boundary");
        assert!(
            got.warnings
                .iter()
                .any(|w| w.starts_with("output_truncated:")),
            "{:?}",
            got.warnings
        );
    }

    #[test]
    fn a_huge_field_stops_the_conversion_at_the_output_budget() {
        let mut csv = b"a,b\n1,2\n3,\"".to_vec();
        csv.extend(std::iter::repeat_n(b'x', 1 << 20));
        csv.extend(b"\"\n5,6\n");
        let opts = Options {
            limits: crate::Limits {
                max_output_bytes: 256 << 10,
                ..crate::Limits::default()
            },
            ..Options::default()
        };
        let got = crate::convert(&csv, crate::Format::Csv, &opts).unwrap();
        assert!(
            got.markdown.starts_with("| a | b |"),
            "{}",
            &got.markdown[..40]
        );
        assert!(!got.markdown.contains("| 5 | 6 |"));
        assert!(
            got.warnings
                .iter()
                .any(|w| w.starts_with("output_truncated:")),
            "{:?}",
            got.warnings
        );
    }

    #[test]
    fn identity_bitmask_straddling_64b_and_bounded_render_match_exact_reference() {
        // 构造跨越 64 字节边界的各类 CSV 字段：单空格、双空格、首尾空格、转义符、引号与多字节 UTF-8
        let mut csv = String::from("c0,c1,c2,c3\n");
        for pad in 0..=70 {
            let p = "a".repeat(pad);
            csv.push_str(&format!("{p},single space,double  space, lead\n"));
            csv.push_str(&format!("{p},trail ,a|b*c,\"quoted, \"\"x\"\"\"\n"));
            csv.push_str(&format!("{p},中文 文本,tab\there,ok-123.45\n"));
        }
        // 与旧版逐字符解析 + md::escape + md::cell 逐格严格比对
        let ref_rows = records_reference(&csv, ',');
        let mut ref_grid = Grid::default();
        for row in &ref_rows {
            for cell in row {
                ref_grid.push_escaped_cell(cell);
            }
            ref_grid.end_row();
        }
        let full_ref = ref_grid.render();
        let got_full = convert_text(&csv, &Options::default()).unwrap();
        assert_eq!(got_full.markdown, full_ref);

        // 验证 Grid::render_bounded 在各类精确截断边界下与全量渲染后裁剪完全字节一致
        for cap in [
            0usize,
            1,
            15,
            32,
            64,
            127,
            128,
            255,
            512,
            4096,
            full_ref.len() - 1,
            full_ref.len(),
            full_ref.len() + 1,
        ] {
            let mut opts = Options::default();
            opts.limits.max_output_bytes = cap;
            let got = crate::convert(csv.as_bytes(), crate::Format::Csv, &opts).unwrap();
            let mut want = full_ref.clone();
            let truncated = want.len() > cap;
            if truncated {
                // 按 budget::clip 同等语义截断至行边界
                let mut end = cap;
                while end > 0 && !want.is_char_boundary(end) {
                    end -= 1;
                }
                if let Some(nl) = want[..end].rfind('\n') {
                    want.truncate(nl + 1);
                } else {
                    want.truncate(end);
                }
            }
            assert_eq!(got.markdown, want, "cap={cap}");
            assert_eq!(
                got.warnings
                    .iter()
                    .any(|w| w.starts_with("output_truncated:")),
                truncated,
                "cap={cap} warnings={:?}",
                got.warnings
            );
        }
    }
}
