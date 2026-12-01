//! 各格式共用的 Markdown 输出：先收集成块，最后统一渲染（GFM）。
//!
//! 硬件加速与零冗余拷贝设计：
//! - [`escape_into`]、[`cell_into`] 与融合单遍 [`Grid::push_escaped_cell`] 均基于
//!   2-nibble `vpshufb` / `vqtbl1q_u8` SIMD 分类器（Langdale & Lemire, VLDB 2019），
//!   无特殊字节的纯文本直接整段 `memcpy`；
//! - [`Grid::render_into`] 预计算精确输出字节数后单次 `reserve`，以原始指针直写消除逐字节边界检查；
//! - [`render`] 零临时 `String` 直写段落行首转义、标题与列表项；
//! - [`squeeze`] / [`squeeze_into`] 消除二次修剪分配并提供 ASCII 快路径。

use std::fmt::Write as _;

use crate::hw::scan;

/// 一个 Markdown 块。行内文字由调用方用 [`escape`] 处理好（行内的加粗、链接等记号已经拼进去）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Block {
    Heading(u8, String),
    Para(String),
    /// 列表项：嵌套层级（0 起）、是否有序、编号、文字。
    Item {
        level: u8,
        ordered: bool,
        number: u32,
        text: String,
    },
    /// 第一行当表头。单元格是已经转义好的行内文字。
    Table(Vec<Vec<String>>),
    /// 连续存放的表格，输出与 [`Block::Table`] 完全相同。
    Grid(Grid),
    /// 原样输出（例如 `<!-- slide 3 -->`、脚注定义）。
    Raw(String),
}

/// 渲染成 Markdown：块之间空一行，相邻的列表项之间不空行。
pub(crate) fn render(blocks: &[Block]) -> String {
    let est: usize = blocks
        .iter()
        .map(|b| match b {
            Block::Heading(_, t) | Block::Para(t) | Block::Raw(t) => t.len() + 10,
            Block::Item { text, level, .. } => text.len() + usize::from(*level) * 4 + 8,
            Block::Table(rows) => rows.len() * 24,
            Block::Grid(g) => g.text.len() + g.rows() * 16,
        })
        .sum();
    let mut out = String::with_capacity(est + 1);
    let mut prev_item = false;
    for b in blocks {
        let is_item = matches!(b, Block::Item { .. });
        if !out.is_empty() {
            out.push_str(if is_item && prev_item { "\n" } else { "\n\n" });
        }
        prev_item = is_item;
        match b {
            Block::Heading(level, text) => {
                const HASHES: &str = "######";
                out.push_str(&HASHES[..usize::from((*level).clamp(1, 6))]);
                out.push(' ');
                out.push_str(text);
            }
            Block::Para(text) => guard_lines_into(&mut out, text, 0),
            Block::Item {
                level,
                ordered,
                number,
                text,
            } => {
                let indent = usize::from(*level) * 4;
                push_spaces(&mut out, indent);
                let marker_start = out.len();
                if *ordered {
                    let _ = write!(out, "{number}. ");
                } else {
                    out.push_str("- ");
                }
                let marker_len = out.len() - marker_start;
                guard_lines_into(&mut out, text, indent + marker_len);
            }
            Block::Table(rows) => table(&mut out, rows),
            Block::Grid(grid) => grid.render_into(&mut out),
            Block::Raw(s) => out.push_str(s),
        }
    }
    out.push('\n');
    out
}

#[inline]
fn push_spaces(out: &mut String, mut n: usize) {
    const SPACES: &str = "                                ";
    while n > 0 {
        let take = n.min(SPACES.len());
        out.push_str(&SPACES[..take]);
        n -= take;
    }
}

fn table(out: &mut String, rows: &[Vec<String>]) {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    for (i, row) in rows.iter().enumerate() {
        out.push('|');
        for c in 0..cols {
            out.push(' ');
            cell_into(out, row.get(c).map_or("", String::as_str));
            out.push_str(" |");
        }
        if i == 0 {
            out.push_str("\n|");
            for _ in 0..cols {
                out.push_str(" --- |");
            }
        }
        if i + 1 < rows.len() {
            out.push('\n');
        }
    }
}

/// 表格单元格：竖线转义，换行变 `<br>`，空白合一。
#[cfg(test)]
fn cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    cell_into(&mut out, s);
    out
}

/// 表格单元格的文字：各行去掉首尾空白、跳过空行，行之间用 `<br>`；行内的空白压成一个空格，
/// `|` 转义。追加到 `out` 末尾。使用 2-nibble SIMD 扫描快速跳过整段普通字节。
#[inline]
pub(crate) fn cell_into(out: &mut String, s: &str) {
    let b = s.as_bytes();
    let Some(first) = scan::find_cell_special(b) else {
        out.push_str(s);
        return;
    };
    cell_into_slow(out, s, first);
}

fn cell_into_slow(out: &mut String, s: &str, first: usize) {
    let start = out.len();
    let b = s.as_bytes();
    let (mut any, mut line, mut space) = (false, false, false);
    if first > 0 {
        out.push_str(&s[..first]);
        any = true;
        line = true;
    }
    let mut i = first;
    while i < b.len() {
        match b[i] {
            b'\n' => {
                line = false;
                space = false;
                i += 1;
            }
            b'|' => {
                emit_lead(out, start, &mut any, &mut line, &mut space);
                out.push_str("\\|");
                i += 1;
            }
            c if c < 0x80 => {
                space |= line;
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next().expect("char boundary");
                let n = ch.len_utf8();
                if ch.is_whitespace() {
                    space |= line;
                } else {
                    emit_lead(out, start, &mut any, &mut line, &mut space);
                    out.push_str(&s[i..i + n]);
                }
                i += n;
            }
        }
        if i >= b.len() {
            break;
        }
        let next = match scan::find_cell_special(&b[i..]) {
            Some(k) => i + k,
            None => b.len(),
        };
        if next > i {
            emit_lead(out, start, &mut any, &mut line, &mut space);
            out.push_str(&s[i..next]);
            i = next;
        }
    }
}

/// 融合单遍执行 `escape` + `cell_into`（等价于 `cell_into(out, &escape(s))`），消除中间 `String`。
#[inline]
pub(crate) fn escape_cell_into(out: &mut String, s: &str) {
    let b = s.as_bytes();
    let Some(first) = scan::find_cell_or_escape(b) else {
        out.push_str(s);
        return;
    };
    escape_cell_into_slow(out, s, first);
}

fn escape_cell_into_slow(out: &mut String, s: &str, first: usize) {
    let start = out.len();
    let b = s.as_bytes();
    let (mut any, mut line, mut space) = (false, false, false);
    if first > 0 {
        out.push_str(&s[..first]);
        any = true;
        line = true;
    }
    let mut i = first;
    while i < b.len() {
        match b[i] {
            b'\n' => {
                line = false;
                space = false;
                i += 1;
            }
            b'|' => {
                emit_lead(out, start, &mut any, &mut line, &mut space);
                out.push_str("\\|");
                i += 1;
            }
            c @ (b'\\' | b'`' | b'*' | b'_' | b'[' | b']' | b'<' | b'>') => {
                emit_lead(out, start, &mut any, &mut line, &mut space);
                out.push('\\');
                out.push(c as char);
                i += 1;
            }
            c if c < 0x80 => {
                space |= line;
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next().expect("char boundary");
                let n = ch.len_utf8();
                if ch.is_whitespace() {
                    space |= line;
                } else {
                    emit_lead(out, start, &mut any, &mut line, &mut space);
                    out.push_str(&s[i..i + n]);
                }
                i += n;
            }
        }
        if i >= b.len() {
            break;
        }
        let next = match scan::find_cell_or_escape(&b[i..]) {
            Some(k) => i + k,
            None => b.len(),
        };
        if next > i {
            emit_lead(out, start, &mut any, &mut line, &mut space);
            out.push_str(&s[i..next]);
            i = next;
        }
    }
}

/// 输出一个非空白字符之前：新的一行（前面有过内容）先补 `<br>`，行内空白补一个空格
/// （这一格的文字正以 `<br>` 结尾时不补）。`start` 是这一格在 `out` 里的起点。
#[inline(always)]
fn emit_lead(out: &mut String, start: usize, any: &mut bool, line: &mut bool, space: &mut bool) {
    if !*line && *any {
        out.push_str("<br>");
    } else if *space && !out[start..].ends_with("<br>") {
        out.push(' ');
    }
    *any = true;
    *line = true;
    *space = false;
}

/// 行内文字转义：会被当成 Markdown 记号的字符前面加反斜杠。
#[inline]
pub(crate) fn escape(s: &str) -> String {
    let Some(first) = scan::find_md_escape(s.as_bytes()) else {
        return s.to_owned();
    };
    let mut out = String::with_capacity(s.len() + 8);
    escape_into_from(&mut out, s, first);
    out
}

/// [`escape`]，追加到 `out` 末尾（2-nibble SIMD 旁路：无转义符时单次 `memcpy`）。
#[inline]
pub(crate) fn escape_into(out: &mut String, s: &str) {
    let Some(first) = scan::find_md_escape(s.as_bytes()) else {
        out.push_str(s);
        return;
    };
    escape_into_from(out, s, first);
}

fn escape_into_from(out: &mut String, s: &str, first: usize) {
    let b = s.as_bytes();
    out.push_str(&s[..first]);
    out.push('\\');
    let mut run = first;
    let mut i = first + 1;
    while i < b.len() {
        match scan::find_md_escape(&b[i..]) {
            Some(k) => {
                let hit = i + k;
                out.push_str(&s[run..hit]);
                out.push('\\');
                run = hit;
                i = hit + 1;
            }
            None => break,
        }
    }
    out.push_str(&s[run..]);
}

/// 连续存放的表格：各单元格整理好的文字按行顺序写在同一个缓冲区里，另记每格、每行的结束位置。
/// 索引采用 `u32` 紧凑存储（带运行时越界保护，避免自定义超大配额下静默回绕），相比 `usize` 节省 50% 索引带宽。
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Grid {
    text: String,
    cell_ends: Vec<u32>,
    row_ends: Vec<u32>,
}

#[inline(always)]
fn grid_idx_u32(n: usize) -> u32 {
    u32::try_from(n).expect("markdown table exceeds 4 GiB or 4G cells")
}

impl Grid {
    /// 预留行/格/文字容量。
    #[inline]
    pub(crate) fn reserve(&mut self, text_bytes: usize, cells: usize, rows: usize) {
        self.text.reserve(text_bytes);
        self.cell_ends.reserve(cells);
        self.row_ends.reserve(rows);
    }

    /// 当前行追加一格；`escaped` 是已经 [`escape`] 过的行内文字，这里再按单元格整理。
    #[inline]
    pub(crate) fn push_cell(&mut self, escaped: &str) {
        cell_into(&mut self.text, escaped);
        self.cell_ends.push(grid_idx_u32(self.text.len()));
    }

    /// 融合单遍转义并归一化原始文字后追加一格（等价于 `push_cell(&escape(raw))`）。
    #[inline]
    pub(crate) fn push_escaped_cell(&mut self, raw: &str) {
        escape_cell_into(&mut self.text, raw);
        self.cell_ends.push(grid_idx_u32(self.text.len()));
    }

    /// 追加已预归一化或经恒等条件证实无需修改的文字（零扫描直拷）。
    #[inline(always)]
    pub(crate) fn push_raw_cell(&mut self, prenormalized: &str) {
        self.text.push_str(prenormalized);
        self.cell_ends.push(grid_idx_u32(self.text.len()));
    }

    /// 批量追加 `n` 个空单元格。
    #[inline]
    pub(crate) fn push_empty_cells(&mut self, n: usize) {
        let end = grid_idx_u32(self.text.len());
        let new_len = self
            .cell_ends
            .len()
            .checked_add(n)
            .expect("markdown table cell count overflow");
        let _ = grid_idx_u32(new_len);
        self.cell_ends.resize(new_len, end);
    }

    /// 结束当前行。
    #[inline(always)]
    pub(crate) fn end_row(&mut self) {
        self.row_ends.push(grid_idx_u32(self.cell_ends.len()));
    }

    #[inline(always)]
    pub(crate) fn rows(&self) -> usize {
        self.row_ends.len()
    }

    /// 只保留前 `n` 行。
    pub(crate) fn truncate_rows(&mut self, n: usize) {
        if n >= self.row_ends.len() {
            return;
        }
        self.row_ends.truncate(n);
        let cells = self.row_ends.last().copied().unwrap_or(0) as usize;
        self.cell_ends.truncate(cells);
        self.text
            .truncate(self.cell_ends.last().copied().unwrap_or(0) as usize);
    }

    /// 第 `r` 行的单元格。
    fn row(&self, r: usize) -> impl Iterator<Item = &str> {
        let first = if r == 0 {
            0
        } else {
            self.row_ends[r - 1] as usize
        };
        let start = if first == 0 {
            0
        } else {
            self.cell_ends[first - 1] as usize
        };
        let end_cell = self.row_ends[r] as usize;
        self.cell_ends[first..end_cell]
            .iter()
            .scan(start, |at, &end| {
                let end = end as usize;
                let s = &self.text[*at..end];
                *at = end;
                Some(s)
            })
    }

    pub(crate) fn join_rows(&self, row_sep: &str) -> String {
        let mut out = String::new();
        for r in 0..self.rows() {
            if r > 0 {
                out.push_str(row_sep);
            }
            for (i, c) in self.row(r).enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(c);
            }
        }
        out
    }

    /// 渲染成 Markdown 表格（和 `render(&[Block::Table(..)])` 输出相同），第一行当表头。
    #[cfg(test)]
    pub(crate) fn render(&self) -> String {
        let mut out = String::new();
        self.render_into(&mut out);
        out.push('\n');
        out
    }

    /// 带输出上限裁剪提示的渲染：当累计字节超过 `max_bytes` 时多渲染当前完整行后即停止，
    /// 避免在超预算大表（如 100 万行 CSV）上为随后会被 `budget::truncate` 截去的尾部做无意义分配与拷贝；
    /// 保留至少 1 字节超限以确保调用方 `budgeted()` 产生完全一致的 `output_truncated` 警告与截断边界。
    pub(crate) fn render_bounded(&self, max_bytes: usize) -> String {
        let rows = self.rows();
        if rows == 0 {
            return String::new();
        }
        let mut cols = 1usize;
        let mut prev_re = 0usize;
        for &re in &self.row_ends {
            let re = re as usize;
            let n = re - prev_re;
            if n > cols {
                cols = n;
            }
            prev_re = re;
        }
        let sep_bytes = cols
            .checked_mul(6)
            .and_then(|v| v.checked_add(2))
            .expect("markdown table width overflow");
        let per_row_overhead = cols
            .checked_mul(3)
            .and_then(|v| v.checked_add(1))
            .expect("markdown table width overflow");
        let used_text = self
            .row_ends
            .last()
            .copied()
            .and_then(|re| re.checked_sub(1))
            .map_or(0, |last_cell| self.cell_ends[last_cell as usize] as usize);
        let full_bytes = rows
            .checked_mul(per_row_overhead)
            .and_then(|v| v.checked_add(used_text))
            .and_then(|v| v.checked_add(sep_bytes))
            .and_then(|v| v.checked_add(rows - 1))
            .expect("markdown table size overflow");
        if full_bytes <= max_bytes {
            let mut out = String::with_capacity(full_bytes + 1);
            self.render_rows_into(&mut out, rows, cols, full_bytes);
            out.push('\n');
            return out;
        }
        // 精确计算刚好跨越 `max_bytes` 所需渲染的前 `emit_rows` 行及其精确总字节数
        let mut acc = 0usize;
        let mut emit_rows = 0usize;
        let mut prev_text = 0usize;
        for r in 0..rows {
            let re = self.row_ends[r] as usize;
            let text_end = if re == 0 {
                0
            } else {
                self.cell_ends[re - 1] as usize
            };
            let row_text = text_end - prev_text;
            let row_len = per_row_overhead
                .checked_add(row_text)
                .and_then(|v| v.checked_add(if r == 0 { sep_bytes } else { 0 }))
                .and_then(|v| v.checked_add(usize::from(r + 1 < rows)))
                .expect("markdown table size overflow");
            acc = acc
                .checked_add(row_len)
                .expect("markdown table size overflow");
            emit_rows = r + 1;
            prev_text = text_end;
            if acc > max_bytes {
                break;
            }
        }
        // 如果提前截停，最后一行不输出多余尾 `\n`，与 `render_rows_into` 保持一致
        let exact_bytes = if emit_rows < rows { acc - 1 } else { acc };
        let mut out = String::with_capacity(exact_bytes + 1);
        self.render_rows_into(&mut out, emit_rows, cols, exact_bytes);
        out.push('\n');
        out
    }

    /// 将表格追加到 `out`（不含末尾换行）：预计算精确字节数 + 原始指针直写，零中途扩容。
    pub(crate) fn render_into(&self, out: &mut String) {
        let rows = self.rows();
        if rows == 0 {
            return;
        }
        let mut cols = 1usize;
        let mut prev_re = 0usize;
        for &re in &self.row_ends {
            let re = re as usize;
            let n = re - prev_re;
            if n > cols {
                cols = n;
            }
            prev_re = re;
        }
        let sep_bytes = cols
            .checked_mul(6)
            .and_then(|v| v.checked_add(2))
            .expect("markdown table width overflow");
        let per_row_overhead = cols
            .checked_mul(3)
            .and_then(|v| v.checked_add(1))
            .expect("markdown table width overflow");
        let used_text = self
            .row_ends
            .last()
            .copied()
            .and_then(|re| re.checked_sub(1))
            .map_or(0, |last_cell| self.cell_ends[last_cell as usize] as usize);
        let exact_bytes = rows
            .checked_mul(per_row_overhead)
            .and_then(|v| v.checked_add(used_text))
            .and_then(|v| v.checked_add(sep_bytes))
            .and_then(|v| v.checked_add(rows - 1))
            .expect("markdown table size overflow");
        self.render_rows_into(out, rows, cols, exact_bytes);
    }

    fn render_rows_into(
        &self,
        out: &mut String,
        emit_rows: usize,
        cols: usize,
        exact_bytes: usize,
    ) {
        // SAFETY:
        // - `self.text` 为合法 UTF-8，且所有字面分隔符均为纯 ASCII，故写入结果严格为合法 UTF-8。
        // - 先 `reserve(exact_bytes)` 后通过原始指针连续写入精确 `exact_bytes` 字节，无越界写。
        unsafe {
            let vec = out.as_mut_vec();
            vec.reserve(exact_bytes);
            let start_len = vec.len();
            let mut dst = vec.as_mut_ptr().add(start_len);
            let src_base = self.text.as_ptr();
            let cell_ends = self.cell_ends.as_slice();
            let row_ends = self.row_ends.as_slice();

            let mut cell_idx = 0usize;
            let mut text_at = 0usize;
            for r in 0..emit_rows {
                *dst = b'|';
                dst = dst.add(1);
                let row_end_cell = *row_ends.get_unchecked(r) as usize;
                let n = row_end_cell - cell_idx;
                for _ in 0..n {
                    let end = *cell_ends.get_unchecked(cell_idx) as usize;
                    cell_idx += 1;
                    let len = end - text_at;
                    *dst = b' ';
                    dst = dst.add(1);
                    if len > 0 {
                        std::ptr::copy_nonoverlapping(src_base.add(text_at), dst, len);
                        dst = dst.add(len);
                    }
                    *dst = b' ';
                    *dst.add(1) = b'|';
                    dst = dst.add(2);
                    text_at = end;
                }
                for _ in n..cols {
                    *dst = b' ';
                    *dst.add(1) = b' ';
                    *dst.add(2) = b'|';
                    dst = dst.add(3);
                }
                if r == 0 {
                    *dst = b'\n';
                    *dst.add(1) = b'|';
                    dst = dst.add(2);
                    for _ in 0..cols {
                        std::ptr::copy_nonoverlapping(b" --- |".as_ptr(), dst, 6);
                        dst = dst.add(6);
                    }
                }
                if r + 1 < emit_rows {
                    *dst = b'\n';
                    dst = dst.add(1);
                }
            }
            let written = dst.offset_from(vec.as_mut_ptr().add(start_len)) as usize;
            debug_assert_eq!(written, exact_bytes);
            vec.set_len(start_len + written);
        }
    }
}

/// 段内每一行（硬换行之后的续行也会被当成新块的开头）都做行首保护，续行前补 `indent` 个空格。
#[inline]
fn guard_lines_into(out: &mut String, text: &str, indent: usize) {
    if !text.as_bytes().contains(&b'\n') {
        guard_line_start_into(out, text);
        return;
    }
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
            push_spaces(out, indent);
        }
        guard_line_start_into(out, line);
    }
}

/// 段落开头像块记号（标题、引用、列表、分隔线）时转义第一个字符，直写进 `out` 零分配。
#[inline]
fn guard_line_start_into(out: &mut String, text: &str) {
    let t = trim_start_fast(text);
    let b = t.as_bytes();
    let Some(&first) = b.first() else {
        return;
    };
    match first {
        b'#' | b'>' => {
            out.push('\\');
            out.push_str(t);
        }
        b'-' if b.get(1) == Some(&b' ') || b.starts_with(b"---") => {
            out.push('\\');
            out.push_str(t);
        }
        b'+' | b'*' if b.get(1) == Some(&b' ') => {
            out.push('\\');
            out.push_str(t);
        }
        b'=' if b.starts_with(b"===") => {
            out.push('\\');
            out.push_str(t);
        }
        b'0'..=b'9' => {
            let mut digits = 1usize;
            while digits < b.len() && b[digits].is_ascii_digit() {
                digits += 1;
            }
            if digits < 10 && matches!(b.get(digits..digits + 2), Some(b". " | b") ")) {
                out.push_str(&t[..digits]);
                out.push('\\');
                out.push_str(&t[digits..]);
            } else {
                out.push_str(t);
            }
        }
        _ => out.push_str(t),
    }
}

#[inline]
fn trim_start_fast(s: &str) -> &str {
    let b = s.as_bytes();
    let mut n = 0usize;
    while n < b.len() && matches!(b[n], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        n += 1;
    }
    let s = &s[n..];
    if s.as_bytes().first().is_some_and(|&c| c >= 0x80) {
        s.trim_start()
    } else {
        s
    }
}

/// 把连续空白合成一个空格并去掉首尾空白（`\n` 保留，用于单元格和段内换行）。
#[inline]
pub(crate) fn squeeze(s: &str) -> String {
    if scan::is_clean_squeezed(s.as_bytes()) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    squeeze_into_slow(&mut out, s);
    out
}

/// [`squeeze`] 原地追加版（写入 `out`，零二次分配）。
#[inline]
pub(crate) fn squeeze_into(out: &mut String, s: &str) {
    if scan::is_clean_squeezed(s.as_bytes()) {
        out.push_str(s);
        return;
    }
    squeeze_into_slow(out, s);
}

fn squeeze_into_slow(out: &mut String, s: &str) {
    let start = out.len();
    let b = s.as_bytes();
    let mut i = 0usize;
    let mut space = false;
    while i < b.len() {
        let c = b[i];
        if c < 0x80 {
            if c == b'\n' {
                while out.len() > start && out.as_bytes()[out.len() - 1] == b' ' {
                    out.pop();
                }
                if out.len() > start {
                    out.push('\n');
                }
                space = false;
                i += 1;
            } else if matches!(c, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
                space = true;
                i += 1;
            } else {
                // 扫描连续非空白 ASCII 段整块拷贝
                let run = i;
                i += 1;
                while i < b.len() {
                    let x = b[i];
                    if x >= 0x80 || matches!(x, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
                        break;
                    }
                    i += 1;
                }
                if space && out.len() > start && out.as_bytes()[out.len() - 1] != b'\n' {
                    out.push(' ');
                }
                space = false;
                out.push_str(&s[run..i]);
            }
        } else {
            let ch = s[i..].chars().next().expect("char boundary");
            let n = ch.len_utf8();
            if ch.is_whitespace() {
                space = true;
            } else {
                if space && out.len() > start && out.as_bytes()[out.len() - 1] != b'\n' {
                    out.push(' ');
                }
                space = false;
                out.push_str(&s[i..i + n]);
            }
            i += n;
        }
    }
    // 去掉尾部残余换行或空格（与原 `trim_matches(char::is_whitespace)` 等价）
    while out.len() > start && matches!(out.as_bytes()[out.len() - 1], b' ' | b'\n') {
        out.pop();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn renders_blocks_lists_and_tables() {
        let md = render(&[
            Block::Heading(2, "Title".into()),
            Block::Para("# not a heading".into()),
            Block::Item {
                level: 0,
                ordered: true,
                number: 3,
                text: "three".into(),
            },
            Block::Item {
                level: 1,
                ordered: false,
                number: 0,
                text: "sub".into(),
            },
            Block::Item {
                level: 0,
                ordered: false,
                number: 0,
                text: "first\\\n# second".into(),
            },
            Block::Para("line\\\n- not a list".into()),
            Block::Table(vec![
                vec!["a".into(), "b|c".into()],
                vec!["line1\nline2".into()],
            ]),
        ]);
        assert_eq!(
            md,
            "## Title\n\n\\# not a heading\n\n3. three\n    - sub\n- first\\\n  \\# second\n\nline\\\n\\- not a list\n\n| a | b\\|c |\n| --- | --- |\n| line1<br>line2 |  |\n"
        );
    }

    fn cell_reference(s: &str) -> String {
        let mut out = String::new();
        for (i, line) in s
            .split('\n')
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .enumerate()
        {
            if i > 0 {
                out.push_str("<br>");
            }
            let mut space = false;
            for ch in line.chars() {
                if ch.is_whitespace() {
                    space = true;
                    continue;
                }
                if space && !out.is_empty() && !out.ends_with("<br>") {
                    out.push(' ');
                }
                space = false;
                if ch == '|' {
                    out.push('\\');
                }
                out.push(ch);
            }
        }
        out
    }

    fn escape_reference(s: &str) -> String {
        let mut out = String::new();
        for ch in s.chars() {
            if matches!(ch, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>') {
                out.push('\\');
            }
            out.push(ch);
        }
        out
    }

    fn squeeze_reference(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut space = false;
        for ch in s.chars() {
            if ch == '\n' {
                while out.ends_with(' ') {
                    out.pop();
                }
                out.push('\n');
                space = false;
            } else if ch.is_whitespace() {
                space = true;
            } else {
                if space && !out.is_empty() && !out.ends_with('\n') {
                    out.push(' ');
                }
                space = false;
                out.push(ch);
            }
        }
        out.trim_matches(|c: char| c.is_whitespace()).to_string()
    }

    pub(crate) fn tricky_strings(n: usize) -> Vec<String> {
        const ATOMS: &[&str] = &[
            "a", "Bc", " ", "  ", "\t", "\n", "\r", "\r\n", "|", "<br>", "<br> ", "\u{a0}",
            "\u{3000}", "\u{2028}", "\u{85}", "\u{1680}", "\u{205f}", "\u{200b}", "\u{2009}", "é",
            "中文", "Ÿ", "\u{e2}", "*_`", "[x]", "\\", "\"", "\"\"", ",", ";", "x,y", "\u{feff}",
            "😀",
        ];
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        (0..n)
            .map(|_| {
                let len = (next() % 12) as usize;
                (0..len)
                    .map(|_| ATOMS[(next() % ATOMS.len() as u64) as usize])
                    .collect()
            })
            .collect()
    }

    #[test]
    fn byte_run_versions_match_the_char_by_char_ones() {
        for s in tricky_strings(20_000) {
            assert_eq!(cell(&s), cell_reference(&s), "{s:?}");
            assert_eq!(escape(&s), escape_reference(&s), "{s:?}");
            assert_eq!(squeeze(&s), squeeze_reference(&s), "squeeze {s:?}");
            let mut fused = String::new();
            escape_cell_into(&mut fused, &s);
            assert_eq!(fused, cell_reference(&escape_reference(&s)), "fused {s:?}");
            let mut out = String::from("x<br>");
            cell_into(&mut out, &s);
            assert_eq!(out, format!("x<br>{}", cell_reference(&s)), "{s:?}");
        }
    }

    #[test]
    fn grid_renders_like_a_table_block() {
        let rows = vec![
            vec!["a".to_string(), "b|c".into(), "x  y".into()],
            vec!["line1\nline2".into()],
            vec![],
            vec!["".into(), " ".into()],
        ];
        let mut g = Grid::default();
        for row in &rows {
            for c in row {
                g.push_cell(c);
            }
            g.end_row();
        }
        assert_eq!(g.render(), render(&[Block::Table(rows.clone())]));
        g.truncate_rows(2);
        assert_eq!(g.render(), render(&[Block::Table(rows[..2].to_vec())]));
        assert_eq!(g.rows(), 2);

        // 参差表 + 0 格空行在全部截断边界与全量渲染后裁剪按位一致
        let mut jag = Grid::default();
        jag.push_cell("a");
        jag.end_row();
        jag.end_row();
        jag.push_cell("x");
        jag.push_cell("y");
        jag.push_cell("z");
        jag.end_row();
        let full = jag.render();
        for cap in 0..=full.len() + 2 {
            let mut got = jag.render_bounded(cap);
            let mut want = full.clone();
            assert_eq!(got.len() > cap, want.len() > cap, "cap={cap}");
            crate::budget::truncate(&mut got, cap);
            crate::budget::truncate(&mut want, cap);
            assert_eq!(got, want, "cap={cap}");
        }
    }

    #[test]
    fn escapes_markdown_syntax() {
        assert_eq!(escape("a*b_c [x] <y>"), "a\\*b\\_c \\[x\\] \\<y\\>");
        let mut s = String::new();
        guard_line_start_into(&mut s, "1. item");
        assert_eq!(s, "1\\. item");
        s.clear();
        guard_line_start_into(&mut s, "2026 was");
        assert_eq!(s, "2026 was");
        assert_eq!(squeeze("  a \t b \n  c  "), "a b\nc");
    }
}
