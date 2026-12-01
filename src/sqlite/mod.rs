//! SQLite 3 数据库（GeoPackage 也是它）：照公开的文件格式说明读 B 树，不执行任何 SQL。
//! 每张表一个标题和一个 Markdown 表格；列名从 `sqlite_schema` 的建表语句里取。
//! 页、行、输出都有上限；循环引用的页只走一次。
//!
//! 零拷贝与流式优化：
//! - 常规页内记录通过 `Cow::Borrowed` 零拷贝借用数据库页切片，消除逐行 `Vec<u8>` 分配；
//! - 标准 rowid 表直接将每列流式写入 [`md::Grid`]（零 `Vec<Value>`、零逐格 `String` 分配），
//!   UTF-8 文本经 Keiser–Lemire SIMD 校验后融合单遍写入；
//! - 使用位图 `PageSet` 替代 `HashSet<u32>` 检测页循环，O(1) 访存零哈希开销。

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;

use crate::hw::utf8;
use crate::md::{self, Block};
use crate::{Converted, Error, Options, budget, check_deadline};

pub(crate) const MAGIC: &[u8] = b"SQLite format 3\0";

/// 单个记录最多拼这么大（溢出页可以声明很长）。
const MAX_PAYLOAD: usize = 64 << 20;
const MAX_DEPTH: usize = 32;

/// 紧凑页号去重位图（页号落在文件有效页数内时 O(1) 零哈希检测；超 1M 页的巨型库自动溢出至 `HashSet`）。
struct PageSet {
    bits: Vec<u64>,
    max_pages: usize,
    total_pages: usize,
    overflow: Option<HashSet<u32>>,
}

impl PageSet {
    fn new(total_pages: usize) -> Self {
        let cap = total_pages.min(1 << 20);
        Self {
            bits: vec![0u64; (cap + 64) / 64],
            max_pages: cap,
            total_pages,
            overflow: None,
        }
    }

    #[inline]
    fn insert(&mut self, page: u32) -> bool {
        let idx = page as usize;
        if idx == 0 || idx > self.total_pages {
            return false; // 页号 0 或超出文件实际页数，必定无对应页
        }
        if idx > self.max_pages {
            return self.overflow.get_or_insert_with(HashSet::new).insert(page);
        }
        let w = idx >> 6;
        let bit = 1u64 << (idx & 63);
        let prev = self.bits[w];
        if (prev & bit) != 0 {
            return false;
        }
        self.bits[w] = prev | bit;
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(usize),
}

impl Value {
    fn display(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Int(v) => v.to_string(),
            Value::Real(v) => v.to_string(),
            Value::Text(s) => s.clone(),
            Value::Blob(n) => format!("<blob {n} bytes>"),
        }
    }
}

struct Db<'a> {
    data: &'a [u8],
    page_size: usize,
    usable: usize,
    /// 0 UTF-8、1 UTF-16LE、2 UTF-16BE。
    encoding: u8,
}

#[inline(always)]
fn varint(d: &[u8], at: usize) -> Option<(u64, usize)> {
    let b0 = *d.get(at)?;
    if b0 < 0x80 {
        return Some((u64::from(b0), at + 1));
    }
    let mut v = u64::from(b0 & 0x7F);
    for i in 1..8 {
        let b = *d.get(at + i)?;
        v = v << 7 | u64::from(b & 0x7F);
        if b & 0x80 == 0 {
            return Some((v, at + i + 1));
        }
    }
    let b = *d.get(at + 8)?;
    Some((v << 8 | u64::from(b), at + 9))
}

#[inline(always)]
fn be16(d: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes(
        d.get(at..at + 2)?.try_into().ok()?,
    )))
}

#[inline(always)]
fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}

#[inline(always)]
fn read_be_signed(raw: &[u8]) -> i64 {
    let mut x = if raw[0] & 0x80 != 0 { -1i64 } else { 0 };
    for &b in raw {
        x = x << 8 | i64::from(b);
    }
    x
}

impl<'a> Db<'a> {
    fn open(data: &'a [u8]) -> Result<Db<'a>, Error> {
        let bad = || Error::Malformed("broken SQLite header".into());
        if !data.starts_with(MAGIC) {
            return Err(bad());
        }
        let raw = be16(data, 16).ok_or_else(bad)?;
        let page_size = if raw == 1 { 65_536 } else { raw };
        if page_size < 512 || !page_size.is_power_of_two() {
            return Err(bad());
        }
        let reserved = usize::from(*data.get(20).ok_or_else(bad)?);
        let usable = page_size
            .checked_sub(reserved)
            .filter(|u| *u >= 480)
            .ok_or_else(bad)?;
        let encoding = match be32(data, 56).ok_or_else(bad)? {
            2 => 1,
            3 => 2,
            _ => 0,
        };
        Ok(Db {
            data,
            page_size,
            usable,
            encoding,
        })
    }

    #[inline]
    fn total_pages(&self) -> usize {
        self.data.len() / self.page_size
    }

    #[cfg(test)]
    fn payload(&self, page: &'a [u8], at: usize, size: usize, index: bool) -> Option<Vec<u8>> {
        self.payload_cow(page, at, size, index).map(Cow::into_owned)
    }

    #[inline]
    fn page(&self, n: u32) -> Option<&'a [u8]> {
        let at = (n as usize).checked_sub(1)?.checked_mul(self.page_size)?;
        self.data.get(at..at.checked_add(self.page_size)?)
    }

    /// 零拷贝读取完整负载：页内记录直接 `Cow::Borrowed`，仅跨溢出页时拼接到 `Vec<u8>`。
    #[inline]
    fn payload_cow(
        &self,
        page: &'a [u8],
        at: usize,
        size: usize,
        index: bool,
    ) -> Option<Cow<'a, [u8]>> {
        if size > MAX_PAYLOAD {
            return None;
        }
        let u = self.usable;
        let x = if index {
            (u - 12) * 64 / 255 - 23
        } else {
            u - 35
        };
        if size <= x {
            return page.get(at..at.checked_add(size)?).map(Cow::Borrowed);
        }
        let m = (u - 12) * 32 / 255 - 23;
        let k = m + (size - m) % (u - 4);
        let local = if k <= x { k } else { m };
        let mut out = Vec::with_capacity(size.min(self.data.len()));
        out.extend_from_slice(page.get(at..at.checked_add(local)?)?);
        let mut next = be32(page, at + local)?;
        let mut seen = HashSet::new();
        while out.len() < size && next != 0 {
            if !seen.insert(next) {
                return None;
            }
            let p = self.page(next)?;
            next = be32(p, 0)?;
            let take = (size - out.len()).min(u - 4);
            out.extend_from_slice(p.get(4..4 + take)?);
        }
        Some(Cow::Owned(out))
    }

    /// 按顺序走一棵 B 树。`visit` 收到 rowid（索引树没有）和负载切片，返回 false 就停。
    fn walk(
        &self,
        n: u32,
        seen: &mut PageSet,
        depth: usize,
        opts: &Options<'_>,
        visit: &mut dyn FnMut(Option<i64>, &[u8]) -> bool,
    ) -> Result<bool, Error> {
        if depth > MAX_DEPTH || !seen.insert(n) {
            return Ok(true);
        }
        check_deadline(opts)?;
        let Some(page) = self.page(n) else {
            return Ok(true);
        };
        let hdr = if n == 1 { 100 } else { 0 };
        let Some(&kind) = page.get(hdr) else {
            return Ok(true);
        };
        let cells = be16(page, hdr + 3).unwrap_or(0);
        let interior = matches!(kind, 2 | 5);
        if !matches!(kind, 2 | 5 | 10 | 13) {
            return Ok(true);
        }
        let ptrs = hdr + if interior { 12 } else { 8 };
        for i in 0..cells {
            let Some(at) = be16(page, ptrs + i * 2) else {
                break;
            };
            match kind {
                13 => {
                    let Some((size, p)) = varint(page, at) else {
                        continue;
                    };
                    let Some((rowid, p)) = varint(page, p) else {
                        continue;
                    };
                    if let Some(pl) = self.payload_cow(page, p, size as usize, false)
                        && !visit(Some(rowid as i64), &pl)
                    {
                        return Ok(false);
                    }
                }
                5 => {
                    let Some(child) = be32(page, at) else {
                        continue;
                    };
                    if !self.walk(child, seen, depth + 1, opts, visit)? {
                        return Ok(false);
                    }
                }
                10 => {
                    let Some((size, p)) = varint(page, at) else {
                        continue;
                    };
                    if let Some(pl) = self.payload_cow(page, p, size as usize, true)
                        && !visit(None, &pl)
                    {
                        return Ok(false);
                    }
                }
                _ => {
                    let Some(child) = be32(page, at) else {
                        continue;
                    };
                    if !self.walk(child, seen, depth + 1, opts, visit)? {
                        return Ok(false);
                    }
                    let Some((size, p)) = varint(page, at + 4) else {
                        continue;
                    };
                    if let Some(pl) = self.payload_cow(page, p, size as usize, true)
                        && !visit(None, &pl)
                    {
                        return Ok(false);
                    }
                }
            }
        }
        if interior && let Some(right) = be32(page, hdr + 8) {
            return self.walk(right, seen, depth + 1, opts, visit);
        }
        Ok(true)
    }

    #[inline]
    fn text_cow<'b>(&self, raw: &'b [u8]) -> Cow<'b, str> {
        match self.encoding {
            0 => utf8::from_utf8_lossy(raw),
            e => Cow::Owned(utf8::decode_utf16(raw, e == 1, false)),
        }
    }

    /// 解一条记录（供 `sqlite_schema` 和 `WITHOUT ROWID` 表使用）。
    fn record(&self, pl: &[u8], max_cols: usize) -> Vec<Value> {
        let mut out = Vec::new();
        let Some((hsize, mut p)) = varint(pl, 0) else {
            return out;
        };
        let Ok(hsize) = usize::try_from(hsize) else {
            return out;
        };
        let end_head = hsize.min(pl.len());
        let mut body = hsize;
        while p < end_head && out.len() < max_cols {
            let Some((t, q)) = varint(pl, p) else { break };
            p = q;
            let (v, len) = match t {
                0 => (Value::Null, 0),
                1..=6 => {
                    let n = [1usize, 2, 3, 4, 6, 8][t as usize - 1];
                    let Some(end) = body.checked_add(n) else {
                        break;
                    };
                    let Some(raw) = pl.get(body..end) else {
                        break;
                    };
                    (Value::Int(read_be_signed(raw)), n)
                }
                7 => {
                    let Some(end) = body.checked_add(8) else {
                        break;
                    };
                    let Some(raw) = pl.get(body..end) else {
                        break;
                    };
                    (
                        Value::Real(f64::from_be_bytes(raw.try_into().unwrap_or([0; 8]))),
                        8,
                    )
                }
                8 => (Value::Int(0), 0),
                9 => (Value::Int(1), 0),
                10 | 11 => (Value::Null, 0),
                t if t % 2 == 0 => {
                    let n = usize::try_from((t - 12) / 2).unwrap_or(usize::MAX);
                    (Value::Blob(n), n)
                }
                t => {
                    let Ok(n) = usize::try_from((t - 13) / 2) else {
                        break;
                    };
                    let Some(end) = body.checked_add(n) else {
                        break;
                    };
                    let Some(raw) = pl.get(body..end) else {
                        break;
                    };
                    (Value::Text(self.text_cow(raw).into_owned()), n)
                }
            };
            out.push(v);
            body = body.saturating_add(len);
        }
        out
    }

    /// 零分配流式解码标准 rowid 表的一行直接写入 `Grid`，返回 `(row_len, unbilled_bytes)`。
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn stream_row_into_grid(
        &self,
        pl: &[u8],
        rowid: Option<i64>,
        rowid_alias: Option<usize>,
        width: usize,
        max_cols: usize,
        cells_left: usize,
        types_buf: &mut Vec<u64>,
        num_buf: &mut String,
        grid: &mut md::Grid,
    ) -> Option<(usize, usize)> {
        types_buf.clear();
        let (hsize, mut p) = varint(pl, 0)
            .and_then(|(h, p)| Some((usize::try_from(h).ok()?, p)))
            .unwrap_or((0, 0));
        if hsize > 0 {
            let end_head = hsize.min(pl.len());
            let mut body_probe = hsize;
            while p < end_head && types_buf.len() < max_cols {
                let Some((t, q)) = varint(pl, p) else { break };
                p = q;
                let need = match t {
                    0 | 8 | 9 | 10 | 11 => 0usize,
                    1..=6 => [1usize, 2, 3, 4, 6, 8][t as usize - 1],
                    7 => 8,
                    t if t % 2 == 0 => usize::try_from((t - 12) / 2).unwrap_or(usize::MAX),
                    t => {
                        let Ok(n) = usize::try_from((t - 13) / 2) else {
                            break;
                        };
                        n
                    }
                };
                if !matches!(t, 0 | 8 | 9 | 10 | 11) && (t < 12 || t % 2 == 1) {
                    let Some(end) = body_probe.checked_add(need) else {
                        break;
                    };
                    if end > pl.len() {
                        break;
                    }
                    body_probe = end;
                } else {
                    body_probe = body_probe.saturating_add(need);
                }
                types_buf.push(t);
            }
        }
        let row_len = width.max(types_buf.len());
        if row_len > cells_left {
            return None;
        }

        let mut body = hsize;
        let mut unbilled = 0usize;
        for (i, &t) in types_buf.iter().enumerate() {
            match t {
                0 | 10 | 11 => {
                    if rowid_alias == Some(i)
                        && let Some(id) = rowid
                    {
                        num_buf.clear();
                        let _ = write!(num_buf, "{id}");
                        unbilled += num_buf.len();
                        grid.push_raw_cell(num_buf);
                    } else {
                        grid.push_empty_cells(1);
                    }
                }
                1..=6 => {
                    let n = [1usize, 2, 3, 4, 6, 8][t as usize - 1];
                    let v = read_be_signed(&pl[body..body + n]);
                    body += n;
                    num_buf.clear();
                    let _ = write!(num_buf, "{v}");
                    unbilled += num_buf.len();
                    grid.push_raw_cell(num_buf);
                }
                7 => {
                    let v = f64::from_be_bytes(pl[body..body + 8].try_into().unwrap_or([0; 8]));
                    body += 8;
                    num_buf.clear();
                    let _ = write!(num_buf, "{v}");
                    unbilled += num_buf.len();
                    grid.push_raw_cell(num_buf);
                }
                8 => {
                    unbilled += 1;
                    grid.push_raw_cell("0");
                }
                9 => {
                    unbilled += 1;
                    grid.push_raw_cell("1");
                }
                t if t % 2 == 0 => {
                    let n = (t - 12) / 2;
                    body = body.saturating_add(usize::try_from(n).unwrap_or(usize::MAX));
                    num_buf.clear();
                    let _ = write!(num_buf, "\\<blob {n} bytes\\>");
                    // 按未转义展示长度记账，与 `Value::Blob(n).display()` 及 `WITHOUT ROWID` 路径一致
                    unbilled += num_buf.len() - 2;
                    grid.push_raw_cell(num_buf);
                }
                t => {
                    let n = ((t - 13) / 2) as usize;
                    let raw = &pl[body..body + n];
                    body += n;
                    let s = self.text_cow(raw);
                    unbilled += s.len();
                    grid.push_escaped_cell(&s);
                }
            }
        }
        if types_buf.len() < row_len {
            grid.push_empty_cells(row_len - types_buf.len());
        }
        grid.end_row();
        Some((row_len, unbilled))
    }
}

/// 建表语句里的列信息。
#[derive(Debug, Default, PartialEq)]
struct Columns {
    names: Vec<String>,
    /// 存在记录里是 NULL、值等于 rowid 的列。
    rowid_alias: Option<usize>,
    /// WITHOUT ROWID 表的主键列：记录里排在最前。
    without_rowid_key: Option<Vec<usize>>,
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() >= 2 {
        let (a, z) = (b[0], b[b.len() - 1]);
        if (a == b'"' && z == b'"')
            || (a == b'`' && z == b'`')
            || (a == b'[' && z == b']')
            || (a == b'\'' && z == b'\'')
        {
            return s[1..s.len() - 1].to_owned();
        }
    }
    s.to_owned()
}

/// 按顶层逗号切，括号和引号里的不算。
fn split_top(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut quote, mut start) = (0usize, None::<char>, 0usize);
    for (i, c) in s.char_indices() {
        match (quote, c) {
            (Some('['), ']') => quote = None,
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`' | '[') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn first_word(s: &str) -> String {
    let s = s.trim_start();
    let b = s.as_bytes();
    let close = match b.first() {
        Some(b'"') => Some('"'),
        Some(b'`') => Some('`'),
        Some(b'[') => Some(']'),
        Some(b'\'') => Some('\''),
        _ => None,
    };
    if let Some(c) = close
        && let Some(end) = s[1..].find(c)
    {
        return s[..end + 2].to_owned();
    }
    s.split(|c: char| c.is_whitespace() || c == '(')
        .next()
        .unwrap_or("")
        .to_owned()
}

fn parse_columns(sql: &str) -> Columns {
    let mut out = Columns::default();
    let Some(open) = sql.find('(') else {
        return out;
    };
    let body = &sql[open + 1..];
    let (mut depth, mut quote, mut close) = (1usize, None::<char>, None);
    for (i, c) in body.char_indices() {
        match (quote, c) {
            (Some('['), ']') => quote = None,
            (Some(q), _) if q == c => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'' | '`' | '[') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let Some(close) = close else { return out };
    let tail = body[close + 1..].to_ascii_uppercase();
    let without_rowid = tail.contains("WITHOUT") && tail.contains("ROWID");
    let mut key: Vec<String> = Vec::new();
    let mut types: Vec<String> = Vec::new();
    for part in split_top(&body[..close]) {
        let part = part.trim();
        let word = first_word(part);
        let upper = word.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "CHECK" | "FOREIGN"
        ) {
            let up = part.to_ascii_uppercase();
            if let Some(i) = up.find("PRIMARY")
                && let Some(a) = part[i..].find('(')
                && let Some(b) = part[i + a..].find(')')
            {
                for k in split_top(&part[i + a + 1..i + a + b]) {
                    key.push(unquote(&first_word(k)));
                }
            }
            continue;
        }
        let rest = part[word.len()..].to_ascii_uppercase();
        let col = unquote(&word);
        if rest.contains("PRIMARY KEY") {
            key.push(col.clone());
        }
        types.push(rest.split_whitespace().next().unwrap_or("").to_owned());
        out.names.push(col);
    }
    let positions: Vec<usize> = key
        .iter()
        .filter_map(|k| out.names.iter().position(|n| n.eq_ignore_ascii_case(k)))
        .collect();
    if without_rowid {
        out.without_rowid_key = Some(positions);
    } else if let [only] = positions[..]
        && types[only] == "INTEGER"
    {
        out.rowid_alias = Some(only);
    }
    out
}

pub(crate) fn convert(bytes: &[u8], opts: &Options<'_>) -> Result<Converted, Error> {
    let db = Db::open(bytes)?;
    let mut tables: Vec<(String, u32, String)> = Vec::new();
    let mut schema_seen = PageSet::new(db.total_pages());
    db.walk(1, &mut schema_seen, 0, opts, &mut |_, pl| {
        let row = db.record(pl, 16);
        if let [
            Value::Text(kind),
            Value::Text(name),
            _,
            Value::Int(root),
            sql,
            ..,
        ] = &row[..]
            && kind == "table"
            && *root > 0
            && !name.starts_with("sqlite_")
            && let Value::Text(sql) = sql
        {
            tables.push((name.clone(), *root as u32, sql.clone()));
        }
        true
    })?;
    let mut blocks = Vec::new();
    let mut warnings = Vec::new();
    let mut cells = 0usize;
    let max_cells = opts.limits.max_cells;
    let max_cols = opts.limits.max_columns.max(32);
    let mut types_buf: Vec<u64> = Vec::with_capacity(32);
    let mut num_buf = String::with_capacity(32);

    for (name, root, sql) in &tables {
        check_deadline(opts)?;
        blocks.push(Block::Heading(2, md::escape(name)));
        let cols = parse_columns(sql);
        let mut grid = md::Grid::default();
        if !cols.names.is_empty() {
            for n in &cols.names {
                grid.push_escaped_cell(n);
            }
            grid.end_row();
        }
        let width = cols.names.len();
        let order: Option<Vec<usize>> = cols.without_rowid_key.as_ref().map(|key| {
            let mut o = key.clone();
            o.extend((0..width).filter(|i| !key.contains(i)));
            o
        });
        let mut over = false;
        let mut unbilled = 0usize;
        let mut scratch: Vec<String> = Vec::new();
        let mut table_seen = PageSet::new(db.total_pages());
        db.walk(*root, &mut table_seen, 0, opts, &mut |rowid, pl| {
            if budget::exhausted() {
                return false;
            }
            if let Some(ord) = &order {
                let vals = db.record(pl, max_cols);
                let row_len = width.max(vals.len());
                if cells + row_len > max_cells {
                    over = true;
                    return false;
                }
                scratch.clear();
                scratch.resize(row_len, String::new());
                for (i, v) in vals.iter().enumerate() {
                    let col = ord.get(i).copied().unwrap_or(i);
                    let text = match (v, cols.rowid_alias, rowid) {
                        (Value::Null, Some(a), Some(id)) if a == col => id.to_string(),
                        _ => v.display(),
                    };
                    unbilled += text.len();
                    if let Some(slot) = scratch.get_mut(col) {
                        *slot = md::escape(&md::squeeze(&text));
                    }
                }
                for cell in &scratch {
                    grid.push_cell(cell);
                }
                grid.end_row();
                cells += row_len;
            } else {
                let cells_left = max_cells.saturating_sub(cells);
                match db.stream_row_into_grid(
                    pl,
                    rowid,
                    cols.rowid_alias,
                    width,
                    max_cols,
                    cells_left,
                    &mut types_buf,
                    &mut num_buf,
                    &mut grid,
                ) {
                    Some((row_len, billed)) => {
                        cells += row_len;
                        unbilled += billed;
                    }
                    None => {
                        over = true;
                        return false;
                    }
                }
            }
            if unbilled >= budget::BATCH {
                let ok = budget::spend(unbilled);
                unbilled = 0;
                if !ok {
                    return false;
                }
            }
            true
        })?;
        if unbilled > 0 {
            budget::spend(unbilled);
        }
        if over {
            warnings.push(format!("cells_truncated: stopped at {max_cells} cells"));
        }
        if grid.rows() > 0 {
            blocks.push(Block::Grid(grid));
        }
        if over || budget::exhausted() {
            break;
        }
    }
    Ok(Converted {
        markdown: if blocks.is_empty() {
            String::new()
        } else {
            md::render(&blocks)
        },
        warnings,
        parts: tables.len(),
        ..Default::default()
    })
}

#[cfg(test)]
pub(crate) mod tests;
