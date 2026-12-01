//! 工作表（worksheet，ECMA-376 18.3）：流式读单元格，只留有内容的，最后排成表。

use std::borrow::Cow;

use super::Book;
use super::pivot::{Area, format_at};
use crate::md::Grid;
use crate::xml::{FastXlsx, Reader, Tok, local_name};
use crate::{Error, Options, budget};

/// 表里连续这么多个空行以上就不再原样输出（稀疏的大表）。
const MAX_EMPTY_RUN: u32 = 1000;

#[derive(Clone, Copy)]
enum CellKind {
    Num,
    Shared,
    InlineStr,
    Bool,
    Text,
}

#[derive(Clone, Copy)]
enum CellVal {
    /// 预归一化共享字符串下标（零扫描直拷）。
    Shared(u32),
    /// 保证不含空白/换行/`|` 的纯展示串（数值 General / 布尔），零扫描直拷。
    PlainRange(u32, u32),
    /// 需经 `md::cell_into` 归一化的字符串范围。
    Range(u32, u32),
    Bool(bool),
}

/// 快速解析纯 ASCII 无符号 32 位整数（跳过 `str::parse` 通用路径）。
#[inline(always)]
fn parse_u32_fast(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 10 {
        return s.trim().parse().ok();
    }
    let mut v = 0u64;
    for &c in b {
        let d = c.wrapping_sub(b'0');
        if d > 9 {
            return s.trim().parse().ok();
        }
        v = v * 10 + u64::from(d);
    }
    u32::try_from(v).ok()
}

/// 读一个工作表，返回表格（第一行是表头）。`budget` 是剩下可输出的单元格数，用完就截断并警告。
pub(super) fn read(
    xml: &str,
    book: &Book,
    pivots: &[Area],
    opts: &Options<'_>,
    budget: &mut usize,
    warnings: &mut Vec<String>,
) -> Result<Grid, Error> {
    let max_cols = u32::try_from(opts.limits.max_columns).unwrap_or(u32::MAX);
    let mut cells: Vec<(u32, u32, CellVal)> =
        Vec::with_capacity((xml.len() / 48).min(*budget).min(1 << 18));
    let mut owned_text = String::with_capacity((xml.len() / 8).min(2 << 20));
    let mut inline_buf = String::new();
    let mut row = 0u32;
    let mut col = 0u32;
    let mut dropped_cols = false;
    let mut truncated = false;
    let mut is_sorted = true;
    let mut prev_coord = (0u32, 0u32);
    let mut c0 = u32::MAX;
    let mut c1 = 0u32;
    let mut est_grid_bytes = 0usize;

    let mut hidden_cols: Vec<(u32, u32)> = Vec::new();
    let mut hidden_row = false;
    let mut hidden_rows: Vec<u32> = Vec::new();
    let mut unbilled = 0usize;
    let mut r = Reader::new(xml);
    loop {
        let (rr, cc, kind, style, v_cow, inline_str): (
            u32,
            u32,
            CellKind,
            usize,
            Cow<'_, str>,
            &str,
        ) = if let Some(fast) = r.try_fast_xlsx() {
            match fast {
                FastXlsx::Row { r: r_attr, hidden } => {
                    row = r_attr
                        .and_then(parse_u32_fast)
                        .unwrap_or_else(|| row.saturating_add(1));
                    col = 0;
                    hidden_row = hidden;
                    if hidden_row {
                        hidden_rows.push(row);
                    }
                    if row.is_multiple_of(4096) {
                        crate::check_deadline(opts)?;
                    }
                    continue;
                }
                FastXlsx::Cell {
                    r: r_attr,
                    t: t_attr,
                    s: s_attr,
                    v,
                } => {
                    let pos = r_attr.and_then(cell_ref);
                    let kind = match t_attr {
                        None => CellKind::Num,
                        Some("s") => CellKind::Shared,
                        Some("inlineStr") => CellKind::InlineStr,
                        Some("b") => CellKind::Bool,
                        Some("e" | "str" | "d") => CellKind::Text,
                        _ => CellKind::Num,
                    };
                    let style = s_attr.and_then(parse_u32_fast).unwrap_or(0) as usize;
                    let (rr, cc) = pos.unwrap_or((row, col.saturating_add(1)));
                    row = rr;
                    col = cc;
                    (rr, cc, kind, style, Cow::Borrowed(v), "")
                }
            }
        } else {
            let Some(t) = r.next()? else { break };
            let Tok::Start(name, a) = t else { continue };
            match local_name(name) {
                "c" => {
                    let mut pos = None;
                    let mut kind = CellKind::Num;
                    let mut style: usize = 0;
                    for (k, raw_val) in a.raw() {
                        match local_name(k) {
                            "r" => {
                                if !raw_val.as_bytes().contains(&b'&') {
                                    pos = cell_ref(raw_val);
                                } else {
                                    let val = crate::xml::unescape(raw_val);
                                    pos = cell_ref(&val);
                                }
                            }
                            "t" => {
                                let val: Cow<'_, str> = if !raw_val.as_bytes().contains(&b'&') {
                                    Cow::Borrowed(raw_val)
                                } else {
                                    crate::xml::unescape(raw_val)
                                };
                                kind = match val.as_ref() {
                                    "s" => CellKind::Shared,
                                    "inlineStr" => CellKind::InlineStr,
                                    "b" => CellKind::Bool,
                                    "e" | "str" | "d" => CellKind::Text,
                                    _ => CellKind::Num,
                                };
                            }
                            "s" => {
                                style = if !raw_val.as_bytes().contains(&b'&') {
                                    parse_u32_fast(raw_val).unwrap_or(0) as usize
                                } else {
                                    crate::xml::unescape(raw_val).parse().unwrap_or(0)
                                };
                            }
                            _ => {}
                        }
                    }
                    let (rr, cc) = pos.unwrap_or((row, col.saturating_add(1)));
                    row = rr;
                    col = cc;
                    let v_cow = cell_content_cow(&mut r, &mut inline_buf)?;
                    (rr, cc, kind, style, v_cow, inline_buf.as_str())
                }
                "row" => {
                    row = a
                        .get_raw("r")
                        .and_then(parse_u32_fast)
                        .unwrap_or_else(|| row.saturating_add(1));
                    col = 0;
                    hidden_row = flag(a.get_raw("hidden"));
                    if hidden_row {
                        hidden_rows.push(row);
                    }
                    if row.is_multiple_of(4096) {
                        crate::check_deadline(opts)?;
                    }
                    continue;
                }
                "col" => {
                    if flag(a.get("hidden").as_deref())
                        && let (Some(lo), Some(hi)) = (
                            a.get("min").and_then(|v| v.parse::<u32>().ok()),
                            a.get("max").and_then(|v| v.parse::<u32>().ok()),
                        )
                        && lo <= hi
                    {
                        hidden_cols.push((lo, hi));
                    }
                    continue;
                }
                "mergeCells" | "conditionalFormatting" | "dataValidations" | "extLst" => {
                    r.skip()?;
                    continue;
                }
                _ => continue,
            }
        };

        if hidden_row
            || (!hidden_cols.is_empty()
                && hidden_cols.iter().any(|&(lo, hi)| (lo..=hi).contains(&cc)))
        {
            continue;
        }
        if cc > max_cols {
            dropped_cols = true;
            continue;
        }
        let (val, text_len, out_len) = match kind {
            CellKind::Shared => {
                let Some(idx) = parse_u32_fast(&v_cow) else {
                    continue;
                };
                let Some((cell_s, raw_len, non_empty)) = book.shared.get(idx as usize) else {
                    continue;
                };
                if !non_empty {
                    continue;
                }
                (CellVal::Shared(idx), raw_len, cell_s.len())
            }
            CellKind::InlineStr => {
                if inline_str.trim().is_empty() {
                    continue;
                }
                let start = u32::try_from(owned_text.len())
                    .map_err(|_| Error::TooLarge("sheet text buffer"))?;
                owned_text.push_str(inline_str);
                let end = u32::try_from(owned_text.len())
                    .map_err(|_| Error::TooLarge("sheet text buffer"))?;
                let n = (end - start) as usize;
                (CellVal::Range(start, end), n, n)
            }
            CellKind::Bool => {
                let b = v_cow.trim() == "1";
                let n = if b { 4 } else { 5 };
                (CellVal::Bool(b), n, n)
            }
            CellKind::Text => {
                if v_cow.trim().is_empty() {
                    continue;
                }
                let start = u32::try_from(owned_text.len())
                    .map_err(|_| Error::TooLarge("sheet text buffer"))?;
                owned_text.push_str(&v_cow);
                let end = u32::try_from(owned_text.len())
                    .map_err(|_| Error::TooLarge("sheet text buffer"))?;
                let n = (end - start) as usize;
                (CellVal::Range(start, end), n, n)
            }
            CellKind::Num if v_cow.is_empty() => continue,
            CellKind::Num => {
                let start = owned_text.len();
                let pivot_fmt = if pivots.is_empty() {
                    None
                } else {
                    format_at(pivots, rr, cc)
                };
                let plain = book.number_into(&v_cow, style, pivot_fmt, &mut owned_text);
                let end = owned_text.len();
                if end == start || (!plain && owned_text[start..end].trim().is_empty()) {
                    owned_text.truncate(start);
                    continue;
                }
                let n = end - start;
                let s32 = u32::try_from(start).map_err(|_| Error::TooLarge("sheet text buffer"))?;
                let e32 = u32::try_from(end).map_err(|_| Error::TooLarge("sheet text buffer"))?;
                let cv = if plain {
                    CellVal::PlainRange(s32, e32)
                } else {
                    CellVal::Range(s32, e32)
                };
                (cv, n, n)
            }
        };
        if cells.len() >= *budget {
            truncated = true;
            break;
        }
        if (rr, cc) < prev_coord {
            is_sorted = false;
        }
        prev_coord = (rr, cc);
        if cc < c0 {
            c0 = cc;
        }
        if cc > c1 {
            c1 = cc;
        }
        unbilled += text_len;
        est_grid_bytes += out_len;
        cells.push((rr, cc, val));
        if unbilled >= budget::BATCH {
            let ok = budget::spend(unbilled);
            unbilled = 0;
            if !ok {
                break;
            }
        }
    }
    if unbilled > 0 {
        budget::spend(unbilled);
    }
    if dropped_cols {
        warnings.push(format!(
            "columns_dropped: columns beyond {max_cols} were dropped"
        ));
    }
    if cells.is_empty() {
        return Ok(Grid::default());
    }
    if !hidden_cols.is_empty() || !hidden_rows.is_empty() {
        hidden_rows.sort_unstable();
        c0 = u32::MAX;
        c1 = 0;
        for c in &mut cells {
            let shift: u32 = hidden_cols
                .iter()
                .filter(|&&(lo, hi)| lo <= hi && hi < c.1)
                .fold(0u32, |acc, &(lo, hi)| {
                    acc.saturating_add(hi.saturating_sub(lo).saturating_add(1))
                });
            c.1 -= shift.min(c.1.saturating_sub(1));
            c.0 =
                c.0.saturating_sub(hidden_rows.partition_point(|&r| r < c.0) as u32);
            if c.1 < c0 {
                c0 = c.1;
            }
            if c.1 > c1 {
                c1 = c.1;
            }
        }
        is_sorted = false;
    }
    let Some(width) = (c1 - c0)
        .checked_add(1)
        .and_then(|w| usize::try_from(w).ok())
    else {
        return Err(Error::TooLarge("sheet column span"));
    };
    if !is_sorted {
        cells.sort_by_key(|c| (c.0, c.1));
    }

    let mut grid = Grid::default();
    let est_rows = (cells.len() / width.max(1)).max(1);
    grid.reserve(est_grid_bytes, cells.len().min(*budget), est_rows);
    let mut last_row = 0u32;
    let mut skipped = 0u64;
    let mut cut = false;
    let mut idx = 0usize;
    while idx < cells.len() {
        let rr = cells[idx].0;
        let mut row_end = idx + 1;
        while row_end < cells.len() && cells[row_end].0 == rr {
            row_end += 1;
        }
        if grid.rows() > 0 {
            let gap = rr.saturating_sub(last_row).saturating_sub(1);
            if gap > MAX_EMPTY_RUN {
                skipped += u64::from(gap);
            } else {
                for _ in 0..gap {
                    if *budget < width {
                        cut = true;
                        break;
                    }
                    *budget -= width;
                    grid.push_empty_cells(width);
                    grid.end_row();
                }
            }
        }
        if cut || *budget < width {
            cut = true;
            break;
        }
        *budget -= width;
        let mut cur_c = u64::from(c0);
        let mut j = idx;
        while j < row_end {
            let cc = cells[j].1;
            while j + 1 < row_end && cells[j + 1].1 == cc {
                j += 1;
            }
            let cc64 = u64::from(cc);
            if cur_c < cc64 {
                grid.push_empty_cells((cc64 - cur_c) as usize);
            }
            match cells[j].2 {
                CellVal::Shared(i) => grid.push_raw_cell(book.shared.cell_str(i)),
                CellVal::PlainRange(a, b) => {
                    grid.push_raw_cell(&owned_text[a as usize..b as usize])
                }
                CellVal::Range(a, b) => grid.push_cell(&owned_text[a as usize..b as usize]),
                CellVal::Bool(true) => grid.push_raw_cell("TRUE"),
                CellVal::Bool(false) => grid.push_raw_cell("FALSE"),
            }
            cur_c = cc64 + 1;
            j += 1;
        }
        let c1_64 = u64::from(c1);
        if cur_c <= c1_64 {
            grid.push_empty_cells((c1_64 - cur_c + 1) as usize);
        }
        grid.end_row();
        last_row = rr;
        idx = row_end;
    }
    if skipped > 0 {
        warnings.push(format!(
            "skipped {skipped} empty rows inside a sparse sheet"
        ));
    }
    if truncated || cut {
        warnings.push(format!(
            "cells_truncated: sheet truncated at the cell limit ({} cells)",
            opts.limits.max_cells
        ));
    }
    Ok(grid)
}

#[inline(always)]
fn flag(v: Option<&str>) -> bool {
    matches!(v, Some("1" | "true"))
}

/// 单元格里的值 `v`（零拷贝借用）和行内字符串 `is`（复用调用方缓冲区）。公式 `f` 不要。
#[inline]
fn cell_content_cow<'a>(r: &mut Reader<'a>, inline: &mut String) -> Result<Cow<'a, str>, Error> {
    inline.clear();
    let mut v: Cow<'a, str> = Cow::Borrowed("");
    let mut depth = 1;
    while let Some(t) = r.next()? {
        match t {
            Tok::Start(n, _) => match local_name(n) {
                "v" => v = r.text_until_end_cow()?,
                "t" => r.text_until_end_into(inline)?,
                "f" | "rPh" | "extLst" => r.skip()?,
                _ => depth += 1,
            },
            Tok::End(_) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            Tok::Text(_) => {}
        }
    }
    Ok(v)
}

/// `AB12` → (行 12, 列 28)。
#[inline]
pub(super) fn cell_ref(s: &str) -> Option<(u32, u32)> {
    let b = s.as_bytes();
    let mut col = 0u32;
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i];
        let upper = c & !0x20;
        if upper.is_ascii_uppercase() && c.is_ascii_alphabetic() {
            if i == 3 {
                return None;
            }
            col = col * 26 + u32::from(upper - b'A' + 1);
            i += 1;
        } else {
            break;
        }
    }
    if i == 0 || i == b.len() {
        return None;
    }
    let mut row = 0u64;
    for &c in &b[i..] {
        let d = c.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        row = row * 10 + u64::from(d);
        if row > u64::from(u32::MAX) {
            return None;
        }
    }
    Some((row as u32, col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cell_references() {
        assert_eq!(cell_ref("A1"), Some((1, 1)));
        assert_eq!(cell_ref("AB12"), Some((12, 28)));
        assert_eq!(cell_ref("XFD1048576"), Some((1_048_576, 16_384)));
        assert_eq!(cell_ref("A00000000000000000002"), Some((2, 1)));
        assert_eq!(cell_ref("A4294967295"), Some((u32::MAX, 1)));
        assert_eq!(cell_ref("A4294967296"), None);
        assert_eq!(cell_ref("A9999999999999999999999999"), None);
        assert_eq!(cell_ref("12"), None);
    }
}
