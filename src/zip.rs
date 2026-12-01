//! 只读的 ZIP 容器（APPNOTE 6.3.10）：OOXML 和 EPUB 都是 ZIP。
//!
//! 只认中央目录：本地文件头里的大小可能是 0（流式写入时写在数据描述符里），中央目录的才可靠。
//! 支持“不压缩”和 deflate 两种方法、ZIP64。条目按需解压，解压量受 [`Limits`] 约束：
//! 单个条目、整个文件累计、压缩比三道限额，防 ZIP 炸弹。
//!
//! 硬件加速与零拷贝设计：
//! - 合法 UTF-8 条目名直接从输入切片零拷贝借用（`Cow<'a, str>`）；
//! - 开放寻址大小写不敏感 ASCII 哈希索引，彻底消除 `Zip::open` 中的小写化分配与 SipHash；
//! - `read_cow` 对 Stored（method 0）条目零拷贝返回切片借用，Deflate（method 8）走内置
//!   Variant-4 SIMD Inflate（[`crate::hw::inflate`]），校验使用 PCLMULQDQ / ARMv8 CRC-32。

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;

use crate::hw;
use crate::{Error, Limits};

const EOCD_SIG: u32 = 0x0605_4b50;
const EOCD64_SIG: u32 = 0x0606_4b50;
const EOCD64_LOCATOR_SIG: u32 = 0x0706_4b50;
const CENTRAL_SIG: u32 = 0x0201_4b50;
const LOCAL_SIG: u32 = 0x0403_4b50;
/// 解压后大于这么多字节的条目才检查压缩比：小文件压缩比高很正常（全是空格的 XML）。
const RATIO_CHECK_BYTES: u64 = 4 << 20;
const EMPTY_SLOT: u32 = u32::MAX;

struct Entry<'a> {
    name: Cow<'a, str>,
    method: u16,
    flags: u16,
    crc: u32,
    compressed: u64,
    size: u64,
    offset: u64,
}

pub(crate) struct Zip<'a> {
    data: &'a [u8],
    entries: Vec<Entry<'a>>,
    /// 开放寻址 ASCII 大小写不敏感索引（槽位存 `entries` 下标，`u32::MAX` 表示空）。
    slots: Vec<u32>,
    /// 仅当归档含非 ASCII 路径时才构建的 Unicode 大小写映射。
    unicode_map: Option<HashMap<String, usize>>,
    limits: Limits,
    /// 还能解压的字节数（整个文件累计）。
    budget: Cell<u64>,
}

#[inline(always)]
fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
#[inline(always)]
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
#[inline(always)]
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}
fn bad(what: &str) -> Error {
    Error::Malformed(format!("ZIP: {what}"))
}

/// ASCII 大小写不敏感快速哈希（FxHash 混合）。
#[inline]
fn hash_ascii_ci(s: &str) -> usize {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = 0u64;
    for &b in s.as_bytes() {
        let lc = if b.is_ascii_uppercase() { b | 0x20 } else { b };
        h = (h.rotate_left(5) ^ u64::from(lc)).wrapping_mul(K);
    }
    (h ^ (h >> 32)) as usize
}

impl<'a> Zip<'a> {
    pub(crate) fn open(data: &'a [u8], limits: &Limits) -> Result<Self, Error> {
        let (count, cd_offset, cd_size) = end_of_directory(data)?;
        if count > limits.max_zip_entries as u64 {
            return Err(Error::TooLarge("number of ZIP entries"));
        }
        let start = usize::try_from(cd_offset).map_err(|_| bad("directory offset"))?;
        let end = start
            .checked_add(usize::try_from(cd_size).map_err(|_| bad("directory size"))?)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| bad("central directory outside the file"))?;
        let cd = &data[start..end];
        let mut entries = Vec::with_capacity((count as usize).min(cd.len() / 46 + 1));
        let mut at = 0;
        while at + 46 <= cd.len() && u32_at(cd, at) == Some(CENTRAL_SIG) {
            if entries.len() >= limits.max_zip_entries {
                return Err(Error::TooLarge("number of ZIP entries"));
            }
            let flags = u16_at(cd, at + 8).unwrap_or(0);
            let method = u16_at(cd, at + 10).unwrap_or(0);
            let crc = u32_at(cd, at + 16).unwrap_or(0);
            let mut compressed = u64::from(u32_at(cd, at + 20).unwrap_or(0));
            let mut size = u64::from(u32_at(cd, at + 24).unwrap_or(0));
            let name_len = usize::from(u16_at(cd, at + 28).unwrap_or(0));
            let extra_len = usize::from(u16_at(cd, at + 30).unwrap_or(0));
            let comment_len = usize::from(u16_at(cd, at + 32).unwrap_or(0));
            let mut offset = u64::from(u32_at(cd, at + 42).unwrap_or(0));
            let name_at = at + 46;
            let name = cd
                .get(name_at..name_at + name_len)
                .ok_or_else(|| bad("truncated entry name"))?;
            let extra = cd
                .get(name_at + name_len..name_at + name_len + extra_len)
                .unwrap_or_default();
            zip64_extra(extra, &mut size, &mut compressed, &mut offset);
            entries.push(Entry {
                name: hw::utf8::from_utf8_lossy(name),
                method,
                flags,
                crc,
                compressed,
                size,
                offset,
            });
            at = name_at + name_len + extra_len + comment_len;
        }

        if entries.len() >= EMPTY_SLOT as usize {
            return Err(Error::TooLarge("number of ZIP entries"));
        }
        // 开放寻址索引（负载因子 <= 0.5）
        let cap = (entries.len().saturating_mul(2))
            .next_power_of_two()
            .max(16);
        let mask = cap - 1;
        let mut slots = vec![EMPTY_SLOT; cap];
        let mut unicode_map: Option<HashMap<String, usize>> = None;

        for (i, e) in entries.iter().enumerate() {
            let trimmed = e.name.trim_start_matches('/');
            if trimmed.is_ascii() {
                let mut pos = hash_ascii_ci(trimmed) & mask;
                loop {
                    let s = slots[pos];
                    if s == EMPTY_SLOT {
                        slots[pos] = i as u32;
                        break;
                    }
                    let existing = entries[s as usize].name.trim_start_matches('/');
                    if existing.eq_ignore_ascii_case(trimmed) {
                        break; // 同名重复：保留先出现的条目
                    }
                    pos = (pos + 1) & mask;
                }
            } else {
                unicode_map
                    .get_or_insert_with(HashMap::new)
                    .entry(trimmed.to_lowercase())
                    .or_insert(i);
            }
        }

        Ok(Zip {
            data,
            entries,
            slots,
            unicode_map,
            limits: limits.clone(),
            budget: Cell::new(limits.max_total_bytes),
        })
    }

    #[inline]
    fn lookup_index(&self, name: &str) -> Option<usize> {
        let trimmed = name.trim_start_matches('/');
        if trimmed.is_ascii() {
            let mask = self.slots.len() - 1;
            let mut pos = hash_ascii_ci(trimmed) & mask;
            let mut found = None;
            loop {
                let s = self.slots[pos];
                if s == EMPTY_SLOT {
                    break;
                }
                let idx = s as usize;
                if self.entries[idx]
                    .name
                    .trim_start_matches('/')
                    .eq_ignore_ascii_case(trimmed)
                {
                    found = Some(idx);
                    break;
                }
                pos = (pos + 1) & mask;
            }
            if let Some(umap) = &self.unicode_map
                && let Some(&uidx) = umap.get(&trimmed.to_ascii_lowercase())
            {
                return Some(found.map_or(uidx, |f| f.min(uidx)));
            }
            return found;
        }
        let umap = self.unicode_map.as_ref()?;
        umap.get(&trimmed.to_lowercase()).copied()
    }

    /// 所有条目的名字和解压后的大小（目录里写的），按目录顺序。
    pub(crate) fn names(&self) -> impl Iterator<Item = (&str, u64)> {
        self.entries.iter().map(|e| (e.name.as_ref(), e.size))
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.lookup_index(name).is_some()
    }

    /// 解压或零拷贝借用一个条目：Stored（method 0）条目校验 CRC-32 后直接返回借用，
    /// Deflate（method 8）走内置硬件加速 Inflate。
    pub(crate) fn read_cow(&self, name: &str) -> Result<Option<Cow<'a, [u8]>>, Error> {
        let Some(i) = self.lookup_index(name) else {
            return Ok(None);
        };
        let e = &self.entries[i];
        if e.flags & 1 != 0 {
            return Err(Error::Encrypted);
        }
        if e.size > self.limits.max_entry_bytes {
            return Err(Error::TooLarge("ZIP entry size"));
        }
        if e.size > self.budget.get() {
            return Err(Error::TooLarge("total uncompressed size"));
        }
        if e.size > RATIO_CHECK_BYTES && e.size / e.compressed.max(1) > self.limits.max_ratio {
            return Err(Error::TooLarge("ZIP compression ratio"));
        }
        let at = usize::try_from(e.offset).map_err(|_| bad("entry offset"))?;
        let local = self
            .data
            .get(at..at.checked_add(30).ok_or_else(|| bad("entry offset"))?)
            .ok_or_else(|| bad("entry offset"))?;
        if u32_at(local, 0) != Some(LOCAL_SIG) {
            return Err(bad("missing local file header"));
        }
        let skip = usize::from(u16_at(local, 26).unwrap_or(0))
            .checked_add(usize::from(u16_at(local, 28).unwrap_or(0)))
            .and_then(|n| n.checked_add(30))
            .ok_or_else(|| bad("entry offset"))?;
        let start = at.checked_add(skip).ok_or_else(|| bad("entry offset"))?;
        let raw = usize::try_from(e.compressed)
            .ok()
            .and_then(|n| self.data.get(start..start.checked_add(n)?))
            .ok_or_else(|| bad("entry data outside the file"))?;
        let want = usize::try_from(e.size).map_err(|_| bad("entry size"))?;
        let out: Cow<'a, [u8]> = match e.method {
            0 => {
                if e.compressed != e.size || raw.len() != want {
                    return Err(bad(&format!(
                        "{}: stored size does not match the directory",
                        e.name
                    )));
                }
                Cow::Borrowed(raw)
            }
            8 => {
                let buf = hw::inflate::inflate_raw(raw, want, want)
                    .map_err(|err| bad(&format!("could not inflate {}: {:?}", e.name, err)))?;
                Cow::Owned(buf)
            }
            m => return Err(Error::Unsupported(format!("ZIP compression method {m}"))),
        };
        if out.len() != want {
            return Err(bad(&format!(
                "{}: size does not match the directory",
                e.name
            )));
        }
        if hw::crc32::crc32(&out) != e.crc {
            return Err(bad(&format!("{}: CRC-32 mismatch", e.name)));
        }
        self.budget.set(self.budget.get() - e.size);
        Ok(Some(out))
    }

    /// 解压一个条目；没有这个条目时返回 `None`。名字不分大小写，开头的 `/` 可有可无。
    pub(crate) fn read(&self, name: &str) -> Result<Option<Vec<u8>>, Error> {
        Ok(self.read_cow(name)?.map(Cow::into_owned))
    }

    /// 读一个文本部件（Stored UTF-8 零拷贝借用）；没有时是 `None`。
    pub(crate) fn read_text_cow(&self, name: &str) -> Result<Option<Cow<'a, str>>, Error> {
        let Some(raw) = self.read_cow(name)? else {
            return Ok(None);
        };
        Ok(Some(match raw {
            Cow::Borrowed(b) => crate::xml::decode_borrowed(b),
            Cow::Owned(v) => Cow::Owned(crate::xml::decode(v)),
        }))
    }

    /// 读一个文本部件；没有时是 `None`。UTF-16（带 BOM）转成 UTF-8，其余按 UTF-8，坏字节替换。
    pub(crate) fn read_text(&self, name: &str) -> Result<Option<String>, Error> {
        Ok(self.read_text_cow(name)?.map(Cow::into_owned))
    }
}

/// 找中央目录结尾记录：(条目数, 目录偏移, 目录大小)。
fn end_of_directory(data: &[u8]) -> Result<(u64, u64, u64), Error> {
    if data.len() < 22 {
        return Err(bad("file too small"));
    }
    // 结尾记录后面最多跟 65535 字节的注释
    let floor = data.len().saturating_sub(22 + 65_535);
    let at = (floor..=data.len() - 22)
        .rev()
        .find(|&i| u32_at(data, i) == Some(EOCD_SIG))
        .ok_or_else(|| bad("end of central directory not found"))?;
    let count = u64::from(u16_at(data, at + 10).unwrap_or(0));
    let size = u64::from(u32_at(data, at + 12).unwrap_or(0));
    let offset = u64::from(u32_at(data, at + 16).unwrap_or(0));
    if count != 0xFFFF && size != 0xFFFF_FFFF && offset != 0xFFFF_FFFF {
        return Ok((count, offset, size));
    }
    // ZIP64：结尾记录前面 20 字节是定位记录，指向 ZIP64 结尾记录
    let loc = at
        .checked_sub(20)
        .ok_or_else(|| bad("ZIP64 locator missing"))?;
    if u32_at(data, loc) != Some(EOCD64_LOCATOR_SIG) {
        return Err(bad("ZIP64 locator missing"));
    }
    let rec = u64_at(data, loc + 8)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&r| u32_at(data, r) == Some(EOCD64_SIG))
        .ok_or_else(|| bad("ZIP64 end of directory missing"))?;
    Ok((
        u64_at(data, rec + 32).ok_or_else(|| bad("ZIP64 record"))?,
        u64_at(data, rec + 48).ok_or_else(|| bad("ZIP64 record"))?,
        u64_at(data, rec + 40).ok_or_else(|| bad("ZIP64 record"))?,
    ))
}

/// 中央目录里的 ZIP64 扩展字段（ID 0x0001）：按顺序只放取值为 0xFFFFFFFF 的那几项。
fn zip64_extra(mut extra: &[u8], size: &mut u64, compressed: &mut u64, offset: &mut u64) {
    while extra.len() >= 4 {
        let id = u16_at(extra, 0).unwrap_or(0);
        let len = usize::from(u16_at(extra, 2).unwrap_or(0));
        let body = extra.get(4..4 + len).unwrap_or_default();
        if id == 1 {
            let mut at = 0;
            for v in [size, compressed, offset] {
                if *v == 0xFFFF_FFFF
                    && let Some(x) = u64_at(body, at)
                {
                    *v = x;
                    at += 8;
                }
            }
            return;
        }
        extra = extra.get(4 + len..).unwrap_or_default();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 测试用的最小 ZIP 写入：条目全部不压缩，或者用 miniz_oxide 压缩。
    pub(crate) fn build(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for (name, data, deflate) in entries {
            let crc = hw::crc32::crc32(data);
            let body = if *deflate {
                miniz_oxide::deflate::compress_to_vec(data, 6)
            } else {
                data.to_vec()
            };
            let method: u16 = if *deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            for b in [
                &LOCAL_SIG.to_le_bytes()[..],
                &[20, 0, 0, 0],
                &method.to_le_bytes(),
                &[0; 4],
                &crc.to_le_bytes(),
            ] {
                out.extend_from_slice(b);
            }
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&body);
            cd.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
            cd.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&[0; 4]);
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&(body.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&[0; 12]);
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&EOCD_SIG.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    #[test]
    fn reads_stored_and_deflated_entries_case_insensitively() {
        let z = build(&[
            ("a.txt", b"hello", false),
            ("Dir/B.xml", &[b'x'; 1000], true),
        ]);
        let zip = Zip::open(&z, &Limits::default()).unwrap();
        assert_eq!(zip.read("a.txt").unwrap().unwrap(), b"hello");
        assert_eq!(zip.read("/dir/b.XML").unwrap().unwrap(), vec![b'x'; 1000]);
        assert!(zip.read("missing").unwrap().is_none());
        assert!(zip.contains("DIR/b.xml"));
    }

    #[test]
    fn zip_bombs_hit_the_limits() {
        let big = vec![0u8; 8 << 20];
        let z = build(&[("bomb.xml", &big, true)]);
        let err = Zip::open(&z, &Limits::default()).unwrap().read("bomb.xml");
        assert_eq!(err.unwrap_err(), Error::TooLarge("ZIP compression ratio"));
        let small = Limits {
            max_entry_bytes: 1 << 20,
            ..Limits::default()
        };
        let err = Zip::open(&z, &small).unwrap().read("bomb.xml");
        assert_eq!(err.unwrap_err(), Error::TooLarge("ZIP entry size"));
        let part = vec![b'a'; 600 << 10];
        let z = build(&[("1", &part, false), ("2", &part, false)]);
        let tight = Limits {
            max_total_bytes: 1 << 20,
            ..Limits::default()
        };
        let zip = Zip::open(&z, &tight).unwrap();
        assert!(zip.read("1").is_ok());
        assert_eq!(
            zip.read("2").unwrap_err(),
            Error::TooLarge("total uncompressed size")
        );
    }

    #[test]
    fn stored_entry_sizes_are_verified_before_copying() {
        let data = vec![b'x'; 8 << 20];
        let mut z = build(&[("a", &data, false)]);
        let cd = z
            .windows(4)
            .rposition(|w| w == CENTRAL_SIG.to_le_bytes())
            .unwrap();
        z[cd + 24..cd + 28].copy_from_slice(&1u32.to_le_bytes());
        let zip = Zip::open(&z, &Limits::default()).unwrap();
        let (out, peak) = crate::test_probe::peak(|| zip.read("a"));
        let err = out.unwrap_err();
        assert!(format!("{err:?}").contains("stored size"), "{err:?}");
        assert!(peak < 64 << 10, "peak allocation {peak} bytes");
    }

    #[test]
    fn entry_size_boundary_is_inclusive() {
        let z = build(&[("a", b"hello", false)]);
        let exact = Limits {
            max_entry_bytes: 5,
            ..Limits::default()
        };
        let zip = Zip::open(&z, &exact).unwrap();
        assert_eq!(zip.read("a").unwrap().unwrap(), b"hello");
        let tight = Limits {
            max_entry_bytes: 4,
            ..Limits::default()
        };
        let zip = Zip::open(&z, &tight).unwrap();
        assert_eq!(
            zip.read("a").unwrap_err(),
            Error::TooLarge("ZIP entry size")
        );
    }

    #[test]
    fn lying_sizes_and_garbage_are_errors_not_panics() {
        let mut z = build(&[("a", b"hello world", true)]);
        let cd = z
            .windows(4)
            .rposition(|w| w == CENTRAL_SIG.to_le_bytes())
            .unwrap();
        z[cd + 24] = 3;
        assert!(matches!(
            Zip::open(&z, &Limits::default()).unwrap().read("a"),
            Err(Error::Malformed(_))
        ));
        for junk in [&b""[..], b"PK\x03\x04", &[0u8; 100]] {
            assert!(Zip::open(junk, &Limits::default()).is_err());
        }
        for cut in [10, 40, 60] {
            let z = build(&[("a", b"hello", false)]);
            if let Ok(zip) = Zip::open(&z[cut..], &Limits::default()) {
                let _ = zip.read("a");
            }
        }
    }

    #[test]
    fn crc32_leading_slash_unicode_and_duplicates() {
        assert_eq!(hw::crc32::crc32(b"123456789"), 0xCBF4_3926);
        let z = build(&[
            ("/sub/Lead.txt", b"first", false),
            ("sub/lead.txt", b"second", false),
            ("Übung/Über.txt", b"uni", true),
            ("\u{212A}.txt", b"kelvin", false),
            ("K.txt", b"ascii-k", false),
            ("empty.txt", b"", false),
        ]);
        let zip = Zip::open(&z, &Limits::default()).unwrap();
        assert_eq!(zip.read("sub/lead.txt").unwrap().unwrap(), b"first");
        assert_eq!(zip.read("/SUB/LEAD.TXT").unwrap().unwrap(), b"first");
        assert_eq!(zip.read("übung/über.txt").unwrap().unwrap(), b"uni");
        assert_eq!(zip.read("ÜBUNG/ÜBER.TXT").unwrap().unwrap(), b"uni");
        assert_eq!(zip.read("k.txt").unwrap().unwrap(), b"kelvin");
        assert_eq!(zip.read("empty.txt").unwrap().unwrap(), b"");

        let mut bad_stored = build(&[("a.txt", b"hello!", false)]);
        let pos = bad_stored.windows(6).position(|w| w == b"hello!").unwrap();
        bad_stored[pos] ^= 1;
        let err = Zip::open(&bad_stored, &Limits::default())
            .unwrap()
            .read("a.txt")
            .unwrap_err();
        assert!(format!("{err:?}").contains("CRC-32"), "{err:?}");

        let mut bad_deflate = build(&[("b.txt", b"aaaaaaaaaaaaaaaa", true)]);
        let cd = bad_deflate
            .windows(4)
            .rposition(|w| w == CENTRAL_SIG.to_le_bytes())
            .unwrap();
        bad_deflate[cd + 16] ^= 1;
        let err = Zip::open(&bad_deflate, &Limits::default())
            .unwrap()
            .read("b.txt")
            .unwrap_err();
        assert!(format!("{err:?}").contains("CRC-32"), "{err:?}");
    }
}
