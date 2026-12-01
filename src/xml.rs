//! 拉取式 XML 读取器，只做 OOXML 和 EPUB 用得到的部分（XML 1.0 的子集）。
//!
//! - 元素、属性、文本、CDATA；注释、处理指令、DOCTYPE（含内部子集）跳过。
//! - 只解码五个预定义实体和数字字符引用；DOCTYPE 里声明的实体一律不展开，原样保留：
//!   外部实体（XXE）和“十亿笑声”在这里根本不会发生。
//! - 空元素 `<a/>` 拆成开始、结束两个事件，调用方按配对处理即可。
//! - 嵌套层数超过 [`MAX_DEPTH`] 报错，防恶意构造的深层嵌套。
//!
//! 硬件加速：
//! - 文本节点使用单遍 SIMD `<`/`&` 联合扫描（[`crate::hw::scan::find_lt_or_amp`]），
//!   先遇 `<` 时零二次扫描直接返回 `Cow::Borrowed`；
//! - 标签尾使用单遍 SIMD `>`/`"`/`'` 扫描（[`crate::hw::scan::find_tag_delim`]）；
//! - `text_until_end_cow` 对叶节点 `<tag>plain</tag>` 提供零拷贝直出快路径；
//! - `decode` / `decode_borrowed` 使用 Keiser–Lemire SIMD UTF-8 校验与 SIMD UTF-16 解码。

use std::borrow::Cow;

use crate::{Error, hw};

pub(crate) const MAX_DEPTH: usize = 512;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Tok<'a> {
    /// 开始标签：带前缀的名字和原始属性串。
    Start(&'a str, Attrs<'a>),
    End(&'a str),
    Text(Cow<'a, str>),
}

/// 工作表热路径解析结果：直接匹配最常见的 `<c ...><v>plain</v></c>`、`<c .../>` 与 `<row ...>`。
pub(crate) enum FastXlsx<'a> {
    Cell {
        r: Option<&'a str>,
        t: Option<&'a str>,
        s: Option<&'a str>,
        v: &'a str,
    },
    Row {
        r: Option<&'a str>,
        hidden: bool,
    },
}

/// 一个开始标签的属性串，按需查找、解码。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Attrs<'a>(&'a str);

impl<'a> Attrs<'a> {
    /// 按本地名（去掉命名空间前缀）取属性值（已反转义）。
    #[inline]
    pub(crate) fn get(&self, local: &str) -> Option<Cow<'a, str>> {
        self.raw()
            .find(|(k, _)| local_name(k) == local)
            .map(|(_, v)| unescape(v))
    }

    /// 按本地名取未反转义的原始属性值切片（适合纯 ASCII 标识/数字属性）。
    #[inline]
    pub(crate) fn get_raw(&self, local: &str) -> Option<&'a str> {
        self.raw()
            .find(|(k, _)| local_name(k) == local)
            .map(|(_, v)| v)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'a str, Cow<'a, str>)> {
        self.raw().map(|(k, v)| (k, unescape(v)))
    }

    /// (名字, 没反转义的值)。`=` 和引号是 ASCII，按字节找，不会落在多字节字符中间。
    #[inline]
    pub(crate) fn raw(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
        let mut s = self.0;
        std::iter::from_fn(move || {
            s = trim_start(s);
            let b = s.as_bytes();
            let mut eq = 0usize;
            while eq < b.len() && b[eq] != b'=' {
                eq += 1;
            }
            if eq >= b.len() {
                return None;
            }
            let key = trim_ascii_end(&s[..eq]);
            let rest = trim_start(&s[eq + 1..]);
            let rb = rest.as_bytes();
            let quote = *rb.first().filter(|c| matches!(c, b'"' | b'\''))?;
            let mut end = 1usize;
            while end < rb.len() && rb[end] != quote {
                end += 1;
            }
            if end >= rb.len() {
                return None;
            }
            let value = &rest[1..end];
            s = &rest[end + 1..];
            Some((key, value))
        })
    }
}

#[inline]
fn trim_ascii_end(s: &str) -> &str {
    let b = s.as_bytes();
    let mut n = b.len();
    while n > 0 && matches!(b[n - 1], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        n -= 1;
    }
    let s = &s[..n];
    if s.as_bytes().last().is_some_and(|&c| c >= 0x80) {
        s.trim_end()
    } else {
        s
    }
}

/// [`str::trim_start`]：先按字节跳过 ASCII 空白，遇到非 ASCII 字节才交给标准库（Unicode 空白）。
#[inline]
fn trim_start(s: &str) -> &str {
    let b = s.as_bytes();
    let mut n = 0usize;
    while n < b.len() && matches!(b[n], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) {
        n += 1;
    }
    let s = &s[n..];
    if s.as_bytes().first().is_some_and(|&b| b >= 0x80) {
        s.trim_start()
    } else {
        s
    }
}

/// `w:p` → `p`。
#[inline]
pub(crate) fn local_name(name: &str) -> &str {
    let b = name.as_bytes();
    let mut i = b.len();
    while i > 0 {
        i -= 1;
        if b[i] == b':' {
            return &name[i + 1..];
        }
    }
    name
}

pub(crate) struct Reader<'a> {
    s: &'a str,
    pos: usize,
    depth: usize,
    /// 空元素的结束事件，下一次 `next` 先给出。
    pending_end: Option<&'a str>,
    /// 还没记进输出预算的文字字节数（攒够 [`crate::budget::BATCH`] 记一次）。
    unbilled: usize,
    /// 输出预算用完了：之后当作文档结束。创建时和记账时各查一次，逐个事件只看这个字段。
    stopped: bool,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(s: &'a str) -> Self {
        Reader {
            s,
            pos: 0,
            depth: 0,
            pending_end: None,
            unbilled: 0,
            stopped: crate::budget::exhausted(),
        }
    }

    /// 记一段文字的字节数；输出预算用完时返回 false（之后当作文档结束）。
    #[inline]
    fn bill(&mut self, n: usize) -> bool {
        self.unbilled += n;
        if self.unbilled < crate::budget::BATCH {
            return true;
        }
        self.stopped = !crate::budget::spend(std::mem::take(&mut self.unbilled));
        !self.stopped
    }

    /// 下一个事件；文档结束时返回 `None`。只有空白的文本照样返回（排版有时依赖它）。
    /// 这次转换的输出预算用完后也返回 `None`：各格式的循环照常收尾，转出的部分保留
    /// （见 `budget` 模块）。
    #[inline]
    pub(crate) fn next(&mut self) -> Result<Option<Tok<'a>>, Error> {
        if let Some(name) = self.pending_end.take() {
            self.depth -= 1;
            return Ok(Some(Tok::End(name)));
        }
        loop {
            let rest = &self.s[self.pos..];
            if rest.is_empty() || self.stopped {
                return Ok(None);
            }
            let rb = rest.as_bytes();
            if rb[0] != b'<' {
                // 单遍联合查找 `<` 或 `&`：绝大多数文本不含 `&`，命中 `<` 即确定无需二次扫描
                match hw::scan::find_lt_or_amp(rb) {
                    Some(end) if rb[end] == b'<' => {
                        self.pos += end;
                        if !self.bill(end) {
                            return Ok(None);
                        }
                        return Ok(Some(Tok::Text(Cow::Borrowed(&rest[..end]))));
                    }
                    Some(amp_at) => {
                        let end = memchr::memchr(b'<', &rb[amp_at + 1..])
                            .map_or(rest.len(), |k| amp_at + 1 + k);
                        self.pos += end;
                        if !self.bill(end) {
                            return Ok(None);
                        }
                        return Ok(Some(Tok::Text(Cow::Owned(unescape_from(
                            &rest[..end],
                            amp_at,
                        )))));
                    }
                    None => {
                        let end = rest.len();
                        self.pos += end;
                        if !self.bill(end) {
                            return Ok(None);
                        }
                        return Ok(Some(Tok::Text(Cow::Borrowed(rest))));
                    }
                }
            }
            if rb.len() >= 2 && (rb[1] == b'!' || rb[1] == b'?') {
                if let Some(body) = rest.strip_prefix("<![CDATA[") {
                    let end = body.find("]]>").ok_or_else(|| bad("unterminated CDATA"))?;
                    self.pos += 9 + end + 3;
                    if !self.bill(end) {
                        return Ok(None);
                    }
                    return Ok(Some(Tok::Text(Cow::Borrowed(&body[..end]))));
                }
                if rest.starts_with("<!--") {
                    let end = rest
                        .find("-->")
                        .ok_or_else(|| bad("unterminated comment"))?;
                    self.pos += end + 3;
                    continue;
                }
                if rest.starts_with("<?") {
                    let end = rest
                        .find("?>")
                        .ok_or_else(|| bad("unterminated processing instruction"))?;
                    self.pos += end + 2;
                    continue;
                }
                self.pos += skip_declaration(rest)?;
                continue;
            }
            let end = tag_end(rest).ok_or_else(|| bad("unterminated tag"))?;
            let inner = &rest[1..end];
            self.pos += end + 1;
            if let Some(name) = inner.strip_prefix('/') {
                self.depth = self.depth.saturating_sub(1);
                return Ok(Some(Tok::End(name.trim())));
            }
            let (inner, empty) = match inner.strip_suffix('/') {
                Some(i) => (i, true),
                None => (inner, false),
            };
            let ib = inner.as_bytes();
            let mut split = 0usize;
            while split < ib.len() && !ib[split].is_ascii_whitespace() {
                split += 1;
            }
            let name = &inner[..split];
            if name.is_empty() {
                return Err(bad("empty tag name"));
            }
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return Err(Error::TooLarge("XML nesting depth"));
            }
            if empty {
                self.pending_end = Some(name);
            }
            return Ok(Some(Tok::Start(name, Attrs(&inner[split..]))));
        }
    }

    /// 跳过当前元素剩下的内容（刚读到它的开始标签之后调用），到它的结束标签为止。
    pub(crate) fn skip(&mut self) -> Result<(), Error> {
        let mut depth = 1;
        while let Some(t) = self.next()? {
            match t {
                Tok::Start(..) => depth += 1,
                Tok::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                Tok::Text(_) => {}
            }
        }
        Ok(())
    }

    /// 叶元素直出快路径：读取到当前元素结束为止的全部文字（对 `<tag>plain</tag>` 零拷贝返回 `Cow::Borrowed`）。
    #[inline]
    pub(crate) fn text_until_end_cow(&mut self) -> Result<Cow<'a, str>, Error> {
        if self.pending_end.take().is_some() {
            self.depth = self.depth.saturating_sub(1);
            return Ok(Cow::Borrowed(""));
        }
        if self.stopped {
            return Ok(Cow::Borrowed(""));
        }
        let rest = &self.s[self.pos..];
        let rb = rest.as_bytes();
        // 快路径：直接匹配 `plain</...>`（不含实体与嵌套子元素，占 <v>/<w:t>/<a:t> 的 99%+）
        if let Some(lt) = hw::scan::find_lt_or_amp(rb)
            && rb[lt] == b'<'
            && rb.get(lt + 1) == Some(&b'/')
        {
            let mut gt = lt + 2;
            while gt < rb.len() {
                let c = rb[gt];
                if c == b'>' {
                    self.pos += gt + 1;
                    self.depth = self.depth.saturating_sub(1);
                    if lt > 0 && !self.bill(lt) {
                        return Ok(Cow::Borrowed(""));
                    }
                    return Ok(Cow::Borrowed(&rest[..lt]));
                }
                if c == b'"' || c == b'\'' {
                    break;
                }
                gt += 1;
            }
        }
        let mut out = String::new();
        self.text_until_end_into_slow(&mut out)?;
        Ok(Cow::Owned(out))
    }

    /// 读到当前元素结束为止，把里面所有文字追加到 `out`（刚读到开始标签之后调用）。
    #[inline]
    pub(crate) fn text_until_end_into(&mut self, out: &mut String) -> Result<(), Error> {
        if self.pending_end.take().is_some() {
            self.depth = self.depth.saturating_sub(1);
            return Ok(());
        }
        if self.stopped {
            return Ok(());
        }
        let rest = &self.s[self.pos..];
        let rb = rest.as_bytes();
        if let Some(lt) = hw::scan::find_lt_or_amp(rb)
            && rb[lt] == b'<'
            && rb.get(lt + 1) == Some(&b'/')
        {
            let mut gt = lt + 2;
            while gt < rb.len() {
                let c = rb[gt];
                if c == b'>' {
                    self.pos += gt + 1;
                    self.depth = self.depth.saturating_sub(1);
                    if lt > 0 && !self.bill(lt) {
                        return Ok(());
                    }
                    out.push_str(&rest[..lt]);
                    return Ok(());
                }
                if c == b'"' || c == b'\'' {
                    break;
                }
                gt += 1;
            }
        }
        self.text_until_end_into_slow(out)
    }

    fn text_until_end_into_slow(&mut self, out: &mut String) -> Result<(), Error> {
        let mut depth = 1;
        while let Some(t) = self.next()? {
            match t {
                Tok::Start(..) => depth += 1,
                Tok::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Text(t) => out.push_str(&t),
            }
        }
        Ok(())
    }

    /// 读到当前元素结束为止，拼出里面所有文字（刚读到开始标签之后调用）。
    pub(crate) fn text_until_end(&mut self) -> Result<String, Error> {
        let mut out = String::new();
        self.text_until_end_into(&mut out)?;
        Ok(out)
    }

    /// XLSX 工作表热路径：单遍字节级匹配 `<c ...><v>plain</v></c>`、`<c .../>` 与 `(</row>)?<row ...>`。
    ///
    /// 任何非标准情形（实体 `&`、公式 `<f>`、行内串 `<is>`、命名空间前缀、预算批次边界等）
    /// 均原封不动保持 reader 状态并返回 `None`，由通用 `Reader::next()` 精确兜底。
    #[inline]
    pub(crate) fn try_fast_xlsx(&mut self) -> Option<FastXlsx<'a>> {
        if self.pending_end.is_some() || self.stopped {
            return None;
        }
        let b = self.s.as_bytes();
        let len = b.len();
        let mut p = self.pos;
        let mut d = self.depth;
        let ws1 = p;
        while p < len && matches!(b[p], b' ' | b'\t' | b'\n' | b'\r') {
            p += 1;
        }
        let mut billed = p - ws1;
        if p + 4 >= len || b[p] != b'<' {
            return None;
        }
        if b[p..].starts_with(b"</row>") {
            p += 6;
            d = d.saturating_sub(1);
            let ws2 = p;
            while p < len && matches!(b[p], b' ' | b'\t' | b'\n' | b'\r') {
                p += 1;
            }
            billed += p - ws2;
            if p + 4 >= len || b[p] != b'<' {
                return None;
            }
        }
        if b[p + 1] == b'c' && matches!(b[p + 2], b' ' | b'>' | b'/') {
            if d + 2 > MAX_DEPTH {
                return None;
            }
            let mut q = p + 2;
            let mut attr_r = None;
            let mut attr_t = None;
            let mut attr_s = None;
            let empty = loop {
                while q < len && matches!(b[q], b' ' | b'\t' | b'\n' | b'\r') {
                    q += 1;
                }
                if q >= len {
                    return None;
                }
                let c = b[q];
                if c == b'>' {
                    q += 1;
                    break false;
                }
                if c == b'/' && q + 1 < len && b[q + 1] == b'>' {
                    q += 2;
                    break true;
                }
                let k_start = q;
                while q < len
                    && !matches!(
                        b[q],
                        b'=' | b':'
                            | b'>'
                            | b'<'
                            | b' '
                            | b'\t'
                            | b'\n'
                            | b'\r'
                            | 0x0b
                            | 0x0c
                            | 0x80..=0xFF
                    )
                {
                    q += 1;
                }
                if q >= len || b[q] != b'=' {
                    return None;
                }
                let k = &b[k_start..q];
                q += 1;
                if q >= len || !matches!(b[q], b'"' | b'\'') {
                    return None;
                }
                let quote = b[q];
                q += 1;
                let v_start = q;
                while q < len && b[q] != quote && b[q] != b'&' {
                    q += 1;
                }
                if q >= len || b[q] != quote {
                    return None;
                }
                let val = &self.s[v_start..q];
                q += 1;
                if k.len() == 1 {
                    match k[0] {
                        b'r' => attr_r = Some(val),
                        b't' => attr_t = Some(val),
                        b's' => attr_s = Some(val),
                        _ => {}
                    }
                }
            };
            if empty {
                if self.unbilled + billed >= crate::budget::BATCH {
                    return None;
                }
                self.pos = q;
                self.depth = d;
                self.unbilled += billed;
                return Some(FastXlsx::Cell {
                    r: attr_r,
                    t: attr_t,
                    s: attr_s,
                    v: "",
                });
            }
            if !b[q..].starts_with(b"<v>") {
                return None;
            }
            let v_start = q + 3;
            let mut v_end = v_start;
            while v_end < len {
                let ch = b[v_end];
                if ch == b'<' {
                    break;
                }
                if ch == b'&' {
                    return None;
                }
                v_end += 1;
            }
            if !b[v_end..].starts_with(b"</v></c>") {
                return None;
            }
            let total_bill = billed + (v_end - v_start);
            if self.unbilled + total_bill >= crate::budget::BATCH {
                return None;
            }
            self.pos = v_end + 8;
            self.depth = d;
            self.unbilled += total_bill;
            return Some(FastXlsx::Cell {
                r: attr_r,
                t: attr_t,
                s: attr_s,
                v: &self.s[v_start..v_end],
            });
        }
        if b[p..].starts_with(b"<row") && matches!(b[p + 4], b' ' | b'>') {
            if d + 1 > MAX_DEPTH {
                return None;
            }
            let mut q = p + 4;
            let mut attr_r = None;
            let mut seen_hidden = false;
            let mut hidden = false;
            loop {
                while q < len && matches!(b[q], b' ' | b'\t' | b'\n' | b'\r') {
                    q += 1;
                }
                if q >= len {
                    return None;
                }
                let c = b[q];
                if c == b'>' {
                    q += 1;
                    break;
                }
                if c == b'/' {
                    return None;
                }
                let k_start = q;
                while q < len
                    && !matches!(
                        b[q],
                        b'=' | b':'
                            | b'>'
                            | b'<'
                            | b' '
                            | b'\t'
                            | b'\n'
                            | b'\r'
                            | 0x0b
                            | 0x0c
                            | 0x80..=0xFF
                    )
                {
                    q += 1;
                }
                if q >= len || b[q] != b'=' {
                    return None;
                }
                let k = &b[k_start..q];
                q += 1;
                if q >= len || !matches!(b[q], b'"' | b'\'') {
                    return None;
                }
                let quote = b[q];
                q += 1;
                let v_start = q;
                while q < len && b[q] != quote && b[q] != b'&' {
                    q += 1;
                }
                if q >= len || b[q] != quote {
                    return None;
                }
                let val = &self.s[v_start..q];
                q += 1;
                if k == b"r" && attr_r.is_none() {
                    attr_r = Some(val);
                } else if k == b"hidden" && !seen_hidden {
                    seen_hidden = true;
                    hidden = matches!(val, "1" | "true");
                }
            }
            if self.unbilled + billed >= crate::budget::BATCH {
                return None;
            }
            self.pos = q;
            self.depth = d + 1;
            self.unbilled += billed;
            return Some(FastXlsx::Row { r: attr_r, hidden });
        }
        None
    }

    /// 跳过带可选属性的简单非空开始标签（`prefix` 如 `b"<w:r"`），返回 `>` 后的字节偏移；
    /// 遇自闭合 `/>` 或不匹配返回 `None`。
    #[inline(always)]
    fn skip_open_tag(b: &[u8], pos: usize, prefix: &[u8]) -> Option<usize> {
        let rest = b.get(pos..)?;
        if !rest.starts_with(prefix) {
            return None;
        }
        let mut q = pos + prefix.len();
        let next = *b.get(q)?;
        if next == b'>' {
            return Some(q + 1);
        }
        if !matches!(next, b' ' | b'\t' | b'\n' | b'\r') {
            return None;
        }
        q += 1;
        while q < b.len() {
            match b[q] {
                b'>' => {
                    if b[q - 1] == b'/' {
                        return None;
                    }
                    return Some(q + 1);
                }
                qch @ (b'"' | b'\'') => {
                    let close = memchr::memchr(qch, &b[q + 1..])?;
                    q = q + 1 + close + 1;
                }
                _ => q += 1,
            }
        }
        None
    }

    /// 刚读到 `<w:p>` / `<a:p>` 开始标签后，尝试直接匹配单 run 纯文本段
    /// `<run_open ...><text_open ...>plain<close_seq>`；失败时 reader 状态完全不变。
    #[inline]
    pub(crate) fn try_fast_plain_run(
        &mut self,
        run_open: &[u8],
        text_open: &[u8],
        close_seq: &[u8],
    ) -> Option<&'a str> {
        if self.pending_end.is_some() || self.stopped || self.depth + 2 > MAX_DEPTH {
            return None;
        }
        let b = self.s.as_bytes();
        let p = Self::skip_open_tag(b, self.pos, run_open)?;
        let t_start = Self::skip_open_tag(b, p, text_open)?;
        let lt = hw::scan::find_lt_or_amp(&b[t_start..])?;
        if b[t_start + lt] != b'<' {
            return None;
        }
        let t_end = t_start + lt;
        if !b[t_end..].starts_with(close_seq) {
            return None;
        }
        if self.unbilled + lt >= crate::budget::BATCH {
            return None;
        }
        self.pos = t_end + close_seq.len();
        self.depth = self.depth.saturating_sub(1);
        self.unbilled += lt;
        Some(&self.s[t_start..t_end])
    }

    /// 在容器层直接匹配完整单 run 纯文本段 `<para_open ...><run_open ...><text_open ...>plain<close_seq>`；
    /// 失败时 reader 状态完全不变，交由通用 `Reader::next()`。
    #[inline]
    pub(crate) fn try_fast_plain_para(
        &mut self,
        para_open: &[u8],
        run_open: &[u8],
        text_open: &[u8],
        close_seq: &[u8],
    ) -> Option<&'a str> {
        if self.pending_end.is_some() || self.stopped || self.depth + 3 > MAX_DEPTH {
            return None;
        }
        let b = self.s.as_bytes();
        let mut p = self.pos;
        let ws0 = p;
        while p < b.len() && matches!(b[p], b' ' | b'\t' | b'\n' | b'\r') {
            p += 1;
        }
        let ws_len = p - ws0;
        let p_after_para = Self::skip_open_tag(b, p, para_open)?;
        let p_after_run = Self::skip_open_tag(b, p_after_para, run_open)?;
        let t_start = Self::skip_open_tag(b, p_after_run, text_open)?;
        let lt = hw::scan::find_lt_or_amp(&b[t_start..])?;
        if b[t_start + lt] != b'<' {
            return None;
        }
        let t_end = t_start + lt;
        if !b[t_end..].starts_with(close_seq) {
            return None;
        }
        let total_bill = ws_len + lt;
        if self.unbilled + total_bill >= crate::budget::BATCH {
            return None;
        }
        self.pos = t_end + close_seq.len();
        self.unbilled += total_bill;
        Some(&self.s[t_start..t_end])
    }
}

fn bad(what: &str) -> Error {
    Error::Malformed(format!("XML: {what}"))
}

/// 标签结束的 `>`：属性值里的 `>` 不算。使用 SIMD 单遍扫描 `>`、`"`、`'`。
#[inline]
fn tag_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 1usize;
    while i < b.len() {
        let k = hw::scan::find_tag_delim(&b[i..])?;
        let pos = i + k;
        let c = b[pos];
        if c == b'>' {
            return Some(pos);
        }
        // 遇到引号：直接跳到配对的闭合引号
        let close = memchr::memchr(c, &b[pos + 1..])?;
        i = pos + 1 + close + 1;
    }
    None
}

/// `<!DOCTYPE …>`（可能带 `[…]` 内部子集）和其他 `<!…>` 声明的长度。
fn skip_declaration(s: &str) -> Result<usize, Error> {
    let mut bracket = 0usize;
    let mut quote = None;
    for (i, b) in s.bytes().enumerate().skip(2) {
        match (quote, b) {
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if q == b => quote = None,
            (None, b'[') => bracket += 1,
            (None, b']') => bracket = bracket.saturating_sub(1),
            (None, b'>') if bracket == 0 => return Ok(i + 1),
            _ => {}
        }
    }
    Err(bad("unterminated declaration"))
}

/// 解码预定义实体和数字字符引用。其他实体（DTD 里声明的、HTML 的 `&nbsp;`）原样保留。
#[inline]
pub(crate) fn unescape(s: &str) -> Cow<'_, str> {
    let Some(first) = memchr::memchr(b'&', s.as_bytes()) else {
        return Cow::Borrowed(s);
    };
    Cow::Owned(unescape_from(s, first))
}

fn unescape_from(s: &str, first: usize) -> String {
    let mut out = String::with_capacity(s.len());
    out.push_str(&s[..first]);
    let mut rest = &s[first..];
    while let Some(i) = memchr::memchr(b'&', rest.as_bytes()) {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let window = &rest.as_bytes()[..rest.len().min(12)];
        let Some(semi) = window.iter().position(|&b| b == b';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..semi];
        let ch = match name {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            n if n.starts_with("#x") || n.starts_with("#X") => u32::from_str_radix(&n[2..], 16)
                .ok()
                .and_then(char::from_u32),
            n if n.starts_with('#') => n[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// XML 部件的字节转成文本：UTF-16 看 BOM，其余按 UTF-8（坏字节替换），去掉 UTF-8 BOM。
pub(crate) fn decode(bytes: Vec<u8>) -> String {
    match bytes.as_slice() {
        [0xFF, 0xFE, rest @ ..] => hw::utf8::decode_utf16(rest, true, false),
        [0xFE, 0xFF, rest @ ..] => hw::utf8::decode_utf16(rest, false, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => hw::utf8::from_utf8_lossy(rest).into_owned(),
        _ => hw::utf8::decode_utf8_owned(bytes),
    }
}

/// 零拷贝解码借用 XML 切片（无 BOM 的合法 UTF-8 直接借用）。
pub(crate) fn decode_borrowed(bytes: &[u8]) -> Cow<'_, str> {
    match bytes {
        [0xFF, 0xFE, rest @ ..] => Cow::Owned(hw::utf8::decode_utf16(rest, true, false)),
        [0xFE, 0xFF, rest @ ..] => Cow::Owned(hw::utf8::decode_utf16(rest, false, false)),
        [0xEF, 0xBB, 0xBF, rest @ ..] => hw::utf8::from_utf8_lossy(rest),
        _ => hw::utf8::from_utf8_lossy(bytes),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fast_trim_start_matches_the_standard_one() {
        const ATOMS: &[&str] = &[
            " ", "\t", "\n", "\r", "\u{0b}", "\u{0c}", "\u{85}", "\u{a0}", "\u{3000}", "\u{2028}",
            "a", "é", "=", "\"",
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..20_000 {
            let mut s = String::new();
            for _ in 0..8 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                s.push_str(ATOMS[(seed % ATOMS.len() as u64) as usize]);
            }
            assert_eq!(super::trim_start(&s), s.trim_start(), "{s:?}");
        }
        assert_eq!(super::local_name("w:p"), "p");
        assert_eq!(super::local_name("p"), "p");
        assert_eq!(super::local_name("a:b:c"), "c");
    }

    use super::*;

    fn all(s: &str) -> Vec<Tok<'_>> {
        let mut r = Reader::new(s);
        let mut v = Vec::new();
        while let Some(t) = r.next().unwrap() {
            v.push(t);
        }
        v
    }

    #[test]
    fn reads_elements_attributes_text_and_empty_tags() {
        let toks = all(
            r#"<?xml version="1.0"?><!-- c --><w:p a="1 &amp; 2" b='x>y'><w:t>A&lt;B&#x4E2D;&#25991;</w:t><w:br/></w:p>"#,
        );
        let Tok::Start(name, attrs) = &toks[0] else {
            panic!()
        };
        assert_eq!((*name, local_name(name)), ("w:p", "p"));
        assert_eq!(attrs.get("a").as_deref(), Some("1 & 2"));
        assert_eq!(attrs.get("b").as_deref(), Some("x>y"));
        assert_eq!(toks[2], Tok::Text("A<B中文".into()));
        assert_eq!(toks[4], Tok::Start("w:br", Attrs("")));
        assert_eq!(toks[5], Tok::End("w:br"));
        assert_eq!(toks[6], Tok::End("w:p"));
    }

    #[test]
    fn external_and_internal_entities_are_never_expanded() {
        let xml = r#"<?xml version="1.0"?>
<!DOCTYPE r [
  <!ENTITY xxe SYSTEM "file:///etc/passwd">
  <!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;">
]>
<r><t>&xxe;</t><t>&b;</t><t><![CDATA[<raw> & stuff]]></t></r>"#;
        let texts: Vec<String> = all(xml)
            .into_iter()
            .filter_map(|t| match t {
                Tok::Text(s) if !s.trim().is_empty() => Some(s.into_owned()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["&xxe;", "&b;", "<raw> & stuff"]);
    }

    #[test]
    fn deep_nesting_and_truncation_are_errors() {
        let deep = "<a>".repeat(MAX_DEPTH + 1);
        let mut r = Reader::new(&deep);
        let err = loop {
            match r.next() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected an error"),
                Err(e) => break e,
            }
        };
        assert_eq!(err, Error::TooLarge("XML nesting depth"));
        for broken in [
            "<a b='1",
            "<a><!-- x",
            "<a><![CDATA[x",
            "<!DOCTYPE x [ <!ENTITY",
        ] {
            let mut r = Reader::new(broken);
            assert!((0..10).any(|_| r.next().is_err()), "{broken}");
        }
    }

    #[test]
    fn decodes_utf16_and_boms() {
        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("<a>é</a>".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode(le), "<a>é</a>");
        assert_eq!(decode(b"\xEF\xBB\xBF<a/>".to_vec()), "<a/>");
        assert_eq!(unescape("a &nbsp; &#xZZ; & b"), "a &nbsp; &#xZZ; & b");
    }
}
